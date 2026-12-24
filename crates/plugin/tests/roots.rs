use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use plugin::{
    Environment, OperatingSystem, Root, RootError, UserRoot, expand_template, find_root_file,
    resolve_roots, safe_join,
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "pikatok-roots-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn environment(home: &Path, platform: OperatingSystem) -> Environment {
    Environment {
        home: home.to_path_buf(),
        config: Some(home.join("config")),
        data: Some(home.join("data")),
        local_data: Some(home.join("local")),
        cache: Some(home.join("cache")),
        variables: BTreeMap::new(),
        persisted: None,
        platform,
    }
}
fn root(path: &str) -> Root {
    Root {
        id: None,
        env: None,
        path: Some(path.into()),
        windows: None,
        macos: None,
        linux: None,
        json_file: None,
        toml_file: None,
        relative_to: None,
        pointer: None,
        file: None,
        exclusive: None,
    }
}

#[test]
fn templates_and_platform_paths() {
    let tmp = Temp::new();
    for (platform, selected) in [
        (OperatingSystem::Windows, "win"),
        (OperatingSystem::Macos, "mac"),
        (OperatingSystem::Linux, "linux"),
    ] {
        let mut env = environment(tmp.path(), platform);
        env.variables.insert("CUSTOM".into(), "extra".into());
        for (template, expected) in [
            ("{home}/x", "x"),
            ("{config}/x", "config/x"),
            ("{data}/x", "data/x"),
            ("{local_data}/x", "local/x"),
            ("{cache}/x", "cache/x"),
            ("{env:CUSTOM}/x", "extra/x"),
        ] {
            assert_eq!(
                expand_template(template, &env).unwrap(),
                Some(tmp.path().join(expected))
            );
        }
        assert_eq!(expand_template("{env:MISSING}/x", &env).unwrap(), None);
        env.variables.insert("EMPTY".into(), String::new());
        assert_eq!(expand_template("{env:EMPTY}/x", &env).unwrap(), None);
        std::fs::create_dir_all(tmp.path().join(selected)).unwrap();
        let mut r = root("");
        r.path = None;
        r.windows = Some("win".into());
        r.macos = Some("mac".into());
        r.linux = Some("linux".into());
        assert_eq!(
            resolve_roots(&[r], &[], &env).unwrap().roots[0].path,
            tmp.path().join(selected)
        );
    }
    assert!(matches!(
        expand_template(
            "{unknown}",
            &environment(tmp.path(), OperatingSystem::Linux)
        ),
        Err(RootError::InvalidTemplate(_))
    ));
}

#[test]
fn exclusives_groups_and_user_roots() {
    let tmp = Temp::new();
    let env = environment(tmp.path(), OperatingSystem::Linux);
    for name in ["first", "exclusive", "other", "manual"] {
        std::fs::create_dir(tmp.path().join(name)).unwrap();
    }
    for id in [None, Some("group".to_owned())] {
        let mut first = root("first");
        first.id = id.clone();
        let mut exclusive = root("exclusive");
        exclusive.id = id.clone();
        exclusive.exclusive = Some(true);
        let mut other = root("other");
        other.id = Some("other".into());
        let user = UserRoot {
            id: id.clone(),
            path: "manual".into(),
        };
        let result =
            resolve_roots(&[first.clone(), exclusive.clone(), other], &[user], &env).unwrap();
        assert_eq!(
            result
                .roots
                .iter()
                .map(|r| r.path.clone())
                .collect::<Vec<_>>(),
            vec![
                tmp.path().join("manual"),
                tmp.path().join("exclusive"),
                tmp.path().join("other")
            ]
        );
        exclusive.path = Some("missing".into());
        let result = resolve_roots(&[first, exclusive], &[], &env).unwrap();
        assert_eq!(result.roots[0].path, tmp.path().join("first"));
        assert_eq!(result.missing[0].watch_anchor.as_deref(), Some(tmp.path()));
    }
}

#[test]
fn json_candidates_and_anchors() {
    let tmp = Temp::new();
    let env = environment(tmp.path(), OperatingSystem::Linux);
    let mut r = root("");
    r.path = None;
    r.json_file = Some("nested/settings.json".into());
    r.pointer = Some("/path".into());
    let result = resolve_roots(&[r.clone()], &[], &env).unwrap();
    assert!(result.roots.is_empty());
    assert_eq!(result.missing[0].watch_anchor.as_deref(), Some(tmp.path()));
    std::fs::create_dir(tmp.path().join("nested")).unwrap();
    let file = tmp.path().join("nested/settings.json");
    std::fs::write(&file, "{}").unwrap();
    assert!(
        resolve_roots(&[r.clone()], &[], &env)
            .unwrap()
            .roots
            .is_empty()
    );
    std::fs::write(&file, "{\"path\": 1}").unwrap();
    let result = resolve_roots(&[r.clone()], &[], &env).unwrap();
    assert!(result.roots.is_empty());
    assert!(matches!(
        result.errors.as_slice(),
        [RootError::JsonPathNotString(_)]
    ));
    std::fs::write(&file, "{").unwrap();
    let result = resolve_roots(&[r.clone()], &[], &env).unwrap();
    assert!(result.roots.is_empty());
    assert!(matches!(result.errors.as_slice(), [RootError::Json { .. }]));
    std::fs::write(&file, "{\"path\": \"nested/absent/deeper\"}").unwrap();
    let result = resolve_roots(&[r.clone()], &[], &env).unwrap();
    assert_eq!(
        result.missing[0].watch_anchor,
        Some(tmp.path().join("nested"))
    );
    std::fs::create_dir_all(tmp.path().join("nested/absent/deeper")).unwrap();
    assert_eq!(
        resolve_roots(&[r], &[], &env).unwrap().roots[0].path,
        tmp.path().join("nested/absent/deeper")
    );
}

#[test]
fn files_environment_and_ordered_lookup() {
    let tmp = Temp::new();
    let mut env = environment(tmp.path(), OperatingSystem::Linux);
    std::fs::create_dir(tmp.path().join("a")).unwrap();
    std::fs::create_dir(tmp.path().join("b")).unwrap();
    std::fs::write(tmp.path().join("a/token"), "a").unwrap();
    std::fs::write(tmp.path().join("b/token"), "b").unwrap();
    env.variables.insert("DIRECT".into(), "a/token".into());
    let mut file = root("");
    file.path = None;
    file.env = Some("DIRECT".into());
    file.file = Some(true);
    let result = resolve_roots(&[root("b"), root("a"), file], &[], &env).unwrap();
    assert!(result.roots[2].file);
    assert_eq!(
        safe_join(&result.roots[2].path, Path::new(".")).unwrap(),
        std::fs::canonicalize(tmp.path().join("a/token")).unwrap()
    );
    assert_eq!(
        find_root_file(&result.roots, Path::new("token")).unwrap(),
        Some(std::fs::canonicalize(tmp.path().join("b/token")).unwrap())
    );
    assert_eq!(
        find_root_file(&result.roots, Path::new("absent")).unwrap(),
        None
    );
    assert!(matches!(
        safe_join(&tmp.path().join("a"), Path::new("../b/token")),
        Err(RootError::EscapesRoot(_))
    ));
    env.variables.insert("DIRECT".into(), String::new());
    assert!(
        resolve_roots(&[root("{env:DIRECT}")], &[], &env)
            .unwrap()
            .roots
            .is_empty()
    );
    let mut direct = root("");
    direct.path = None;
    direct.env = Some("DIRECT".into());
    assert!(
        resolve_roots(&[direct], &[], &env)
            .unwrap()
            .roots
            .is_empty()
    );
}

#[test]
fn symlink_escape_is_rejected() {
    let tmp = Temp::new();
    std::fs::create_dir(tmp.path().join("inside")).unwrap();
    std::fs::create_dir(tmp.path().join("outside")).unwrap();
    std::fs::write(tmp.path().join("outside/secret"), "x").unwrap();
    #[cfg(unix)]
    let result =
        std::os::unix::fs::symlink(tmp.path().join("outside"), tmp.path().join("inside/link"));
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_dir(
        tmp.path().join("outside"),
        tmp.path().join("inside/link"),
    );
    #[cfg(any(unix, windows))]
    match result {
        Ok(()) => assert!(matches!(
            safe_join(&tmp.path().join("inside"), Path::new("link/secret")),
            Err(RootError::EscapesRoot(_))
        )),
        Err(error)
            if error.kind() == std::io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(1314) =>
        {
            use std::io::Write;
            writeln!(std::io::stderr(), "符号链接权限不足，跳过").unwrap();
        }
        Err(error) => panic!("创建符号链接失败：{error}"),
    }
}

#[test]
fn failing_root_does_not_block_other_roots() {
    let tmp = Temp::new();
    let env = environment(tmp.path(), OperatingSystem::Linux);
    let good = tmp.path().join("good");
    std::fs::create_dir(&good).unwrap();
    let bad_json = tmp.path().join("bad.json");
    std::fs::write(&bad_json, "{").unwrap();
    let bad_type = tmp.path().join("bad_type.json");
    std::fs::write(&bad_type, "{\"path\": 123}").unwrap();

    let mut json_corrupt = root("");
    json_corrupt.path = None;
    json_corrupt.json_file = Some("bad.json".into());
    json_corrupt.pointer = Some("/path".into());

    let mut json_wrong_type = root("");
    json_wrong_type.path = None;
    json_wrong_type.json_file = Some("bad_type.json".into());
    json_wrong_type.pointer = Some("/path".into());

    let bad_user = UserRoot {
        id: None,
        path: PathBuf::from("bad\0path"),
    };
    let good_user = UserRoot {
        id: None,
        path: good.clone(),
    };

    let result = resolve_roots(
        &[json_corrupt, json_wrong_type, root("good")],
        &[bad_user, good_user],
        &env,
    )
    .unwrap();
    assert_eq!(result.roots.len(), 2);
    assert!(result.roots.iter().all(|r| r.path == good));
    assert_eq!(result.errors.len(), 3);
    assert!(matches!(result.errors[0], RootError::Io { .. }));
    assert!(matches!(result.errors[1], RootError::Json { .. }));
    assert!(matches!(result.errors[2], RootError::JsonPathNotString(_)));
}

#[test]
fn config_roots_expand_tilde_and_resolve_relative_to_declared_base() {
    let tmp = Temp::new();
    let mut env = environment(tmp.path(), OperatingSystem::Windows);
    std::fs::create_dir_all(tmp.path().join("base/logs")).unwrap();
    let root: Root = toml::from_str(
        r#"toml_file = "{home}/settings.toml"
pointer = "/storage/session~1dir"
relative_to = "{env:BASE}""#,
    )
    .unwrap();
    let resolve = |env: &Environment| resolve_roots(std::slice::from_ref(&root), &[], env).unwrap();
    assert!(resolve(&env).missing.is_empty());
    env.variables.insert("BASE".into(), "base".into());
    let file = tmp.path().join("settings.toml");
    assert_eq!(resolve(&env).missing[0].path, file);
    for (value, expected) in [
        ("logs", "base/logs"),
        ("~/base/logs", "base/logs"),
        (r"~\base/logs", "base/logs"),
        ("~", ""),
    ] {
        std::fs::write(&file, format!("[storage]\n'session/dir' = '{value}'")).unwrap();
        assert_eq!(resolve(&env).roots[0].path, tmp.path().join(expected));
    }
    for bad in ["[storage", "[storage]", "[storage]\n'session/dir' = 9"] {
        std::fs::write(&file, bad).unwrap();
        let result = resolve_roots(
            &[root.clone(), toml::from_str("path = '{home}'").unwrap()],
            &[],
            &env,
        )
        .unwrap();
        assert_eq!(result.roots.len(), 1);
        assert_eq!(result.errors.len(), 1);
    }
}

#[test]
fn persisted_variables_are_read_once_per_resolution_without_changing_process_or_builtins() {
    use std::sync::atomic::AtomicUsize;
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let tmp = Temp::new();
    let mut env = environment(tmp.path(), OperatingSystem::Windows);
    std::fs::create_dir_all(tmp.path().join("saved/logs")).unwrap();
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    env.variables.extend([
        ("Prüfung".into(), "old".into()),
        ("natural".into(), "logs".into()),
    ]);
    env.persisted = Some(|| {
        CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(BTreeMap::from([
            ("PRÜFUNG".into(), "~/saved".into()),
            ("NATURAL".into(), String::new()),
            ("APPDATA".into(), "not-builtin".into()),
        ]))
    });
    let roots = [
        toml::from_str("env='prüfung'").unwrap(),
        toml::from_str("env='NATURAL'\nrelative_to='{home}/saved'").unwrap(),
        root("{data}"),
    ];
    let result = resolve_roots(&roots, &[], &env).unwrap();
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert!(result.errors.is_empty());
    assert_eq!(
        result
            .roots
            .iter()
            .map(|r| r.path.clone())
            .collect::<Vec<_>>(),
        ["saved", "saved/logs", "data"].map(|p| tmp.path().join(p))
    );
    assert_eq!(env.variables["Prüfung"], "old");
    env.persisted = Some(|| Err(std::io::Error::other("secret fake registry value")));
    let result = resolve_roots(&roots, &[], &env).unwrap();
    assert_eq!(result.roots.len(), 2);
    assert_eq!(result.missing[0].path, tmp.path().join("old"));
    assert_eq!(result.errors.len(), 1);
    assert!(!result.errors[0].to_string().contains("secret"));
}
