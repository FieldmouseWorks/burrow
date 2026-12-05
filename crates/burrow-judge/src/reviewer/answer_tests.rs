use super::*;

fn finding(severity: &str, covers: &str) -> Value {
    json!({
        "path": "src/a.rs",
        "line": 3,
        "severity": severity,
        "title": "t",
        "body": "b",
        "covers": covers,
    })
}

fn answer(findings: Vec<Value>) -> String {
    json!({"findings": findings, "summary": "s"}).to_string()
}

#[test]
fn a_missing_findings_key_is_no_review() {
    // The removed producer read a missing list as an empty one: clean.
    assert!(read(r#"{"summary": "Looks fine."}"#).is_err());
    assert!(read(r#"{"findings": null, "summary": "Looks fine."}"#).is_err());
}

#[test]
fn an_answer_that_isnt_exactly_the_briefs_is_no_review() {
    let with = |f: Value| answer(vec![f]);
    let mut bad = vec![
        String::new(),
        "no findings".into(),
        format!("Here you go: {}", answer(vec![])),
        r#"{"findings": []}"#.into(),
        r#"{"findings": [], "summary": " "}"#.into(),
        r#"{"findings": [], "summary": "s", "verdict": "clean"}"#.into(),
        with(finding("P4", "c")),
        with(finding("p1", "c")),
        with(finding("P1", "")),
        with(json!({"path": "a", "line": 1, "severity": "P1", "title": "t", "body": "b"})),
    ];
    for (k, v) in [
        ("path", json!("/etc/passwd")),
        ("path", json!("src/../../x")),
        ("path", json!("")),
        ("path", json!("a//b")),
        ("line", json!(0)),
        ("line", json!(-1)),
        ("line", json!("3")),
        ("title", json!(" ")),
        ("body", json!("")),
        ("extra", json!(1)),
    ] {
        let mut f = finding("P1", "c");
        f[k] = v;
        bad.push(with(f));
    }
    for text in bad {
        assert!(read(&text).is_err(), "{text}");
    }
}

#[test]
fn a_whole_answer_is_read_as_it_was_given() {
    let mut whole = finding("P2", "c");
    whole["line"] = Value::Null;
    let got = read(&answer(vec![finding("P0", "c"), whole, finding("P3", "")])).unwrap();
    assert_eq!(got.findings.len(), 3);
    assert_eq!(got.findings[1].line, None);
    assert_eq!(got.findings[2].severity, Severity::P3);
    assert!(got.blocks());
    // Whitespace around the object is no reason to refuse it.
    assert!(read(&format!("\n {} \n", answer(vec![]))).is_ok());
}

#[test]
fn only_what_holds_the_merge_makes_it_findings() {
    assert!(!read(&answer(vec![])).unwrap().blocks());
    assert!(!read(&answer(vec![finding("P3", "")])).unwrap().blocks());
    for s in ["P0", "P1", "P2"] {
        assert!(
            read(&answer(vec![finding(s, "c")])).unwrap().blocks(),
            "{s}"
        );
    }
}

#[test]
fn the_schema_asks_for_what_the_reader_takes() {
    let s = schema();
    let finding = &s["properties"]["findings"]["items"];
    let mut keys: Vec<&str> = finding["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["body", "covers", "line", "path", "severity", "title"]
    );
    assert_eq!(finding["required"].as_array().unwrap().len(), keys.len());
    assert_eq!(s["required"], json!(["findings", "summary"]));
    // Every severity the schema lets through is one the reader takes.
    for s in finding["properties"]["severity"]["enum"]
        .as_array()
        .unwrap()
    {
        let s = s.as_str().unwrap();
        assert!(read(&answer(vec![self::finding(s, "c")])).is_ok(), "{s}");
    }
}

#[test]
fn every_key_the_schema_requires_the_reader_requires() {
    // `null` says a finding is about its file as a whole; no `line` at all
    // is an answer that isn't the brief's.
    let s = schema();
    for k in s["properties"]["findings"]["items"]["required"]
        .as_array()
        .unwrap()
    {
        let mut f = finding("P1", "c");
        f.as_object_mut()
            .unwrap()
            .remove(k.as_str().unwrap())
            .unwrap();
        assert!(read(&answer(vec![f])).is_err(), "a finding with no {k}");
    }
    for k in s["required"].as_array().unwrap() {
        let mut a: Value = serde_json::from_str(&answer(vec![])).unwrap();
        a.as_object_mut()
            .unwrap()
            .remove(k.as_str().unwrap())
            .unwrap();
        assert!(read(&a.to_string()).is_err(), "an answer with no {k}");
    }
}
