use napl_redact::{load_config, redact, scan};

#[test]
fn s3_an_allowance_changes_nothing_for_capture_the_sync_filter_and_the_hosted_scan() {
    let workspace = std::env::temp_dir().join(format!("napl-redact-allow-{}", std::process::id()));
    std::fs::create_dir_all(workspace.join(".napl")).unwrap();
    let key = "AKIAQ7ZRN2PMV4XWT6LB";
    let entry = format!(
        r#"{{"path":"a.napl","rule":"aws-access-key-id","sha256":"{}"}}"#,
        "0".repeat(64)
    );
    std::fs::write(
        workspace.join(".napl/redact.json"),
        format!(r#"{{"v":1,"deny":[],"allowInSpec":[{entry}]}}"#),
    )
    .unwrap();
    let config = load_config(&workspace).unwrap();
    let text = format!("the id is {key}");
    let hits = scan(&text, &config);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].class, "secret");
    assert_eq!(redact(&text, &config).text, "the id is [redacted:secret]");
    for refused in [
        r#"{"path":"a.napl","rule":"aws-access-key-id"}"#,
        r#"{"path":"a.napl","rule":"aws-access-key-id","sha256":"abc"}"#,
        r#"{"path":"a.napl","rule":"aws-access-key-id","sha256":"0000000000000000000000000000000000000000000000000000000000000000","why":""}"#,
    ] {
        std::fs::write(
            workspace.join(".napl/redact.json"),
            format!(r#"{{"v":1,"deny":[],"allowInSpec":[{refused}]}}"#),
        )
        .unwrap();
        assert!(load_config(&workspace).is_err(), "{refused}");
    }
    std::fs::remove_dir_all(&workspace).unwrap();
}
