use super::*;

#[test]
fn a_search_matches_titles_with_every_word_in_any_case_and_order() {
    for search in ["", "  ", "hollow", "KNIGHT hol"] {
        assert!(matches("Hollow Knight", search), "{search:?}");
    }
    assert!(!matches("Hollow Knight", "hollow bastion"));
}
