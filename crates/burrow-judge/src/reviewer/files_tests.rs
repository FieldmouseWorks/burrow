use super::*;
use serde_json::json;

#[test]
fn each_side_takes_its_own_lines() {
    let patch = "@@ -1,4 +1,5 @@\n keep\n-gone\n+new\n+newer\n keep\n keep\n@@ -20,2 +21,1 @@\n-old\n stays\n\\ No newline at end of file";
    let got = read(&[json!([{"filename": "src/a.rs", "patch": patch}])]).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].right, [1, 2, 3, 4, 5, 21].into());
    assert_eq!(got[0].left, [2, 20].into());
    assert!(!got[0].bare());
}

#[test]
fn a_file_with_no_patch_has_no_line_to_go_on() {
    let got = read(&[
        json!([{"filename": "big.json"}, {"filename": "logo.png", "patch": null}]),
        json!([{"filename": "new.rs", "patch": "@@ -0,0 +1,2 @@\n+a\n+b"}]),
        json!([{"filename": "gone.rs", "patch": "@@ -1,2 +0,0 @@\n-a\n-b"}]),
    ])
    .unwrap();
    let names: Vec<&str> = got.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["big.json", "logo.png", "new.rs", "gone.rs"]);
    assert!(got[0].bare() && got[1].bare());
    assert_eq!(got[2].right, [1, 2].into());
    assert_eq!(got[3].left, [1, 2].into());
    assert!(got[3].right.is_empty());
}

#[test]
fn a_hunk_whose_start_cant_be_read_counts_none() {
    let got = read(&[json!([{"filename": "a", "patch": "@@ nonsense @@\n+a\n b"}])]).unwrap();
    assert!(got[0].bare());
}

#[test]
fn files_that_cant_be_read_are_refused_whole() {
    for pages in [
        vec![json!({"message": "Not Found"})],
        vec![json!([{"patch": "@@ -1 +1 @@\n+a"}])],
        vec![json!([{"filename": ""}])],
        vec![json!([{"filename": "a", "patch": 1}])],
        vec![json!([{"filename": "a"}]), json!(null)],
    ] {
        assert!(read(&pages).is_err(), "{pages:?}");
    }
}
