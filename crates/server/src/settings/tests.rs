use super::*;

#[test]
fn write_error_hints_at_directory_mount() {
    for code in [16, 18, 30] {
        let m = write_error(&std::io::Error::from_raw_os_error(code));
        assert!(m.contains("mount the config directory"), "{m}");
    }
    let m = write_error(&std::io::Error::from_raw_os_error(13));
    assert!(!m.contains("mount"), "{m}");
}

#[test]
fn atomic_write_failed_rename_leaves_no_temp_file() {
    let d = tempfile::tempdir().unwrap();
    // A non-empty directory in place of the file: the final rename fails.
    let target = d.path().join("config.toml");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("keep"), b"x").unwrap();
    assert!(atomic_write(&target, b"new", None).is_err());
    let left: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, vec!["config.toml".to_string()], "{left:?}");
}

#[test]
fn patch_keeps_comments_and_layout() {
    let src = "# top comment\nlisten = \"127.0.0.1:8317\"\n\n[routing]\n# strategy comment\nstrategy = \"round-robin\"   # inline\nsession_affinity = true\n";
    let mut ch = Map::new();
    ch.insert("routing.strategy".into(), json!("fill-first"));
    let out = patch_document(src, &ch).unwrap();
    assert!(out.contains("# top comment"));
    assert!(out.contains("# strategy comment"));
    assert!(
        out.contains("strategy = \"fill-first\"   # inline"),
        "{out}"
    );
    let c = Config::parse(&out).unwrap();
    assert_eq!(
        c.routing.strategy,
        ciallopa_core::config::Strategy::FillFirst
    );
    // not editable / wrong type
    let mut bad = Map::new();
    bad.insert("listen".into(), json!("0.0.0.0:1"));
    bad.insert("ui.allow_config_write".into(), json!(true));
    bad.insert("routing.session_affinity".into(), json!("yes"));
    assert_eq!(patch_document(src, &bad).unwrap_err().errors.len(), 3);
    // null = back to default
    let mut rm = Map::new();
    rm.insert("routing.session_affinity".into(), Value::Null);
    assert!(!patch_document(src, &rm)
        .unwrap()
        .contains("session_affinity"));
}

#[test]
fn keys_add_remove_all_layouts() {
    for src in [
        "api_keys = [\"sk-plain-0123456789abcdef\"]\n",
        "[[api_keys]]\nlabel = \"a\"\nkey = \"sk-a-0123456789abcdef\"\n",
        "listen = \"127.0.0.1:1\"\n[routing]\nstrategy = \"fill-first\"\n",
    ] {
        let t = add_key(src, "new", "sk-cpa-new-0123456789abcdef", None).unwrap();
        let c = Config::parse(&t).unwrap();
        assert!(c.keys().iter().any(|k| k.label == "new"), "{t}");
        let t2 = change_key(&t, "new", KeyChange::Remove).unwrap();
        let c2 = Config::parse(&t2).unwrap();
        assert!(!c2.keys().iter().any(|k| k.label == "new"));
        assert_eq!(
            c2.routing.strategy,
            Config::parse(src).unwrap().routing.strategy
        );
    }
    let lab = ciallopa_core::config::default_key_label("sk-plain-0123456789abcdef");
    let t = change_key(
        "api_keys = [\"sk-plain-0123456789abcdef\"]\n",
        &lab,
        KeyChange::Remove,
    )
    .unwrap();
    assert!(Config::parse(&t).unwrap().keys().is_empty());
    assert!(change_key("api_keys = []\n", "x", KeyChange::Remove).is_err());
}
