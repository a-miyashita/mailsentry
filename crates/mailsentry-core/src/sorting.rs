//! 分類結果からカテゴリを解決するロジック (docs/specs/03-classification-jev.md #3)。
//!
//! Jev はマルチラベル判定が可能なため、1通のメールが複数カテゴリの基準を
//! 同時に満たす場合がある。本モジュールは `categories.priority` の昇順で
//! 最初にマッチしたカテゴリ1件を採用する、排他的な振り分け方針を実装する。

use crate::jev_client::ClassificationAnswer;
use crate::models::Category;

/// 振り分け先が決定した結果。
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedCategory {
    pub category_name: String,
    pub target_folder: String,
    pub create_folder_if_missing: bool,
    pub probability: f64,
}

/// しきい値を満たすカテゴリの中から、優先順位が最も高い (`priority` が
/// 最小の) 1件を選ぶ。マッチが無ければ `None`。
///
/// `categories` は `priority` 昇順に並んでいることを前提とする
/// (`categories::list_enabled_by_priority` の返り値をそのまま渡せばよい)。
pub fn resolve_category(
    categories: &[Category],
    answers: &[ClassificationAnswer],
) -> Option<ResolvedCategory> {
    categories.iter().find_map(|category| {
        answers
            .iter()
            .find(|a| a.category_name == category.name && a.probability >= category.threshold)
            .map(|answer| ResolvedCategory {
                category_name: category.name.clone(),
                target_folder: category.target_folder.clone(),
                create_folder_if_missing: category.create_folder_if_missing,
                probability: answer.probability,
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn category(name: &str, threshold: f64, priority: i64) -> Category {
        Category {
            id: 0,
            name: name.to_string(),
            rule_type: "jev_classification".to_string(),
            jev_instructions: None,
            target_folder: format!("{name}-folder"),
            threshold,
            priority,
            create_folder_if_missing: true,
            enabled: true,
            preset_id: None,
        }
    }

    fn answer(name: &str, probability: f64) -> ClassificationAnswer {
        ClassificationAnswer {
            category_name: name.to_string(),
            probability,
        }
    }

    #[test]
    fn no_categories_matched_returns_none() {
        let categories = vec![category("spam", 0.5, 0)];
        let answers = vec![answer("spam", 0.2)];
        assert_eq!(resolve_category(&categories, &answers), None);
    }

    #[test]
    fn single_match_above_threshold_is_resolved() {
        let categories = vec![category("spam", 0.5, 0)];
        let answers = vec![answer("spam", 0.51)];

        let resolved = resolve_category(&categories, &answers).unwrap();
        assert_eq!(resolved.category_name, "spam");
        assert_eq!(resolved.target_folder, "spam-folder");
        assert_eq!(resolved.probability, 0.51);
    }

    #[test]
    fn probability_equal_to_threshold_matches() {
        let categories = vec![category("spam", 0.5, 0)];
        let answers = vec![answer("spam", 0.5)];
        assert!(resolve_category(&categories, &answers).is_some());
    }

    #[test]
    fn multiple_matches_use_priority_order_of_input_slice() {
        // categories は呼び出し側で priority 昇順に並べてある想定。
        let categories = vec![category("spam", 0.5, 0), category("newsletter", 0.5, 10)];
        let answers = vec![answer("newsletter", 0.9), answer("spam", 0.9)];

        let resolved = resolve_category(&categories, &answers).unwrap();
        assert_eq!(resolved.category_name, "spam");
    }

    #[test]
    fn falls_through_to_lower_priority_category_when_higher_one_does_not_match() {
        let categories = vec![category("spam", 0.5, 0), category("newsletter", 0.5, 10)];
        let answers = vec![answer("spam", 0.1), answer("newsletter", 0.9)];

        let resolved = resolve_category(&categories, &answers).unwrap();
        assert_eq!(resolved.category_name, "newsletter");
    }
}
