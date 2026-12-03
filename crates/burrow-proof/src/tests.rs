use crate::verdict;

#[test]
fn an_exit_is_a_verdict_only_from_0_to_125() {
    assert_eq!(verdict(0), Some(true));
    for exit in [1, 2, 100, 125] {
        assert_eq!(verdict(exit), Some(false), "{exit}");
    }
    for exit in [126, 127, 128, 137, 143, 255, -1] {
        assert_eq!(verdict(exit), None, "{exit}");
    }
}
