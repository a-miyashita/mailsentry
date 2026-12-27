//! 構成管理ツールなどから、対話入力なしで繰り返し実行できることの確認。

use std::process::Command;

use mailsentry_core::processed::ProcessedRanges;
use mailsentry_core::{SqliteStore, Store};

struct Cli {
    /// すべてのコマンドに付ける引数 (保存先の指定)。
    global: Vec<String>,
}

impl Cli {
    /// 成否と、標準出力・標準エラー出力をつなげたものを返す。
    fn run(&self, args: &[&str]) -> (bool, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_mailsentry-cli"))
            .env_remove("MAILSENTRY_DYNAMODB_TABLE")
            .args(&self.global)
            .args(args)
            .output()
            .unwrap();
        let text = [output.stdout, output.stderr].concat();
        (
            output.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    }

    fn ok(&self, args: &[&str]) -> String {
        let (success, text) = self.run(args);
        assert!(success, "{args:?}: {text}");
        text
    }

    fn fails(&self, args: &[&str]) -> String {
        let (success, text) = self.run(args);
        assert!(!success, "{args:?}: {text}");
        text
    }
}

/// `password` と `key` は、保存先に応じたシークレットの指定方法。
fn check_provisioning(cli: &Cli, store: &dyn Store, password: [&str; 2], key: [&str; 2]) {
    let account = |extra: &[&'static str]| -> Vec<String> {
        // 到達できない接続先にして、誤って接続したら失敗するようにする。
        let base = "account add --name main --host 127.0.0.1 --username user@example.com";
        base.split(' ')
            .chain(password)
            .chain(extra.iter().copied())
            .map(String::from)
            .collect()
    };
    let run = |args: Vec<String>| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli.run(&args)
    };

    // 1回目は登録、2回目以降も成功する。--upsert なしの重複はエラー。
    let upsert = account(&["--upsert", "--port", "1"]);
    let (success, text) = run(upsert.clone());
    assert!(success && text.contains("追加しました"), "{text}");
    let (success, text) = run(upsert);
    assert!(success && text.contains("合わせました"), "{text}");
    assert!(!run(account(&["--port", "1"])).0);
    // 別のメールボックスへの変更は拒否する。
    let (success, text) = run(account(&["--upsert", "--source-folder", "Other"]));
    assert!(!success && text.contains("変更できません"), "{text}");

    for folder in ["Junk", "Spam"] {
        cli.ok(&[
            "category",
            "preset",
            "add",
            "spam",
            "--target-folder",
            folder,
            "--upsert",
        ]);
        cli.ok(&[
            "category",
            "add",
            "--name",
            "news",
            "--target-folder",
            folder,
            "--instructions",
            "newsletter",
            "--upsert",
        ]);
    }
    let list = cli.ok(&["category", "list"]);
    assert_eq!(list.matches("folder=Spam").count(), 2, "{list}");
    assert!(!list.contains("Junk"), "{list}");

    cli.ok(&["jev", "set-key", key[0], key[1]]);

    // 未初期化なら接続を試みる (=失敗する)。記録済みなら接続せずに成功する。
    let mark = ["account", "mark-processed", "main", "--if-uninitialized"];
    cli.fails(&mark);
    let saved = store.find_account("main").unwrap().unwrap();
    let mut ranges = ProcessedRanges::default();
    ranges.insert(1, 9);
    store.save_progress(&saved, &ranges, 42).unwrap();
    assert!(cli.ok(&mark).contains("何もしませんでした"));
    cli.fails(&mark[..3]);
    assert_eq!(store.load_progress(&saved).unwrap(), ranges);

    // ロックが解放されていて、最後まで後始末できる。
    cli.ok(&["account", "remove", "main"]);
    cli.fails(&["account", "remove", "main"]);
    cli.ok(&["category", "remove", "spam"]);
    cli.ok(&["category", "remove", "news"]);
}

#[test]
fn sqlite_can_be_provisioned_repeatedly() {
    let dir = tempfile::tempdir().unwrap();
    let cli = Cli {
        global: vec![
            "--config-dir".into(),
            dir.path().to_str().unwrap().to_string(),
        ],
    };
    cli.ok(&["account", "list"]);
    let store = SqliteStore::open(&dir.path().join("mailsentry.db")).unwrap();
    check_provisioning(
        &cli,
        &store,
        ["--password", "dummy"],
        ["--key", "dummy-key"],
    );

    let text = cli.fails(&["jev", "set-key", "--key-parameter", "/x"]);
    assert!(text.contains("DynamoDB を使う場合にのみ"), "{text}");
}

#[cfg(not(feature = "aws"))]
#[test]
fn dynamodb_option_is_rejected_without_aws_feature() {
    let dir = tempfile::tempdir().unwrap();
    let cli = Cli {
        global: vec![
            "--config-dir".into(),
            dir.path().to_str().unwrap().to_string(),
            "--dynamodb-table".into(),
            "t".into(),
        ],
    };
    let text = cli.fails(&["account", "list"]);
    assert!(text.contains("対応していません"), "{text}");
    // SQLite のファイルを作ってしまわないこと。
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// 環境変数 `MAILSENTRY_TEST_TABLE` に、用意した空のテーブルの名前を指定する。
/// 接続先と認証情報は、AWS SDK の標準の環境変数で指定する。
#[cfg(feature = "aws")]
#[test]
#[ignore = "DynamoDB Local が必要"]
fn dynamodb_can_be_provisioned_repeatedly() {
    let table = std::env::var("MAILSENTRY_TEST_TABLE").unwrap();
    let cli = Cli {
        global: vec!["--dynamodb-table".into(), table.clone()],
    };
    let store = mailsentry_core::DynamoDbStore::connect(table).unwrap();
    check_provisioning(
        &cli,
        &store,
        ["--password-parameter", "/mail/password"],
        ["--key-parameter", "/mail/jev-key"],
    );

    let text = cli.fails(&["jev", "set-key", "--key", "plain"]);
    assert!(text.contains("直接指定できません"), "{text}");
    let text = cli.fails(&["schedule", "status"]);
    assert!(text.contains("対応していません"), "{text}");
}
