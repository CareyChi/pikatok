use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use jiff::Timestamp;
use model::QuotaErrorKind;
use plugin::{Credential, Environment, OperatingSystem, ResolvedRoot, parse_manifest};
use quota::{CredentialError, CredentialReader, SystemCredentialReader, read_credential};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pikatok-credential-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn env(&self, platform: OperatingSystem) -> Environment {
        Environment {
            home: self.0.clone(),
            config: None,
            data: None,
            local_data: None,
            cache: None,
            persisted: None,
            variables: BTreeMap::new(),
            platform,
        }
    }

    fn root(&self, relative: &str) -> ResolvedRoot {
        let path = self.0.join(relative);
        fs::create_dir(&path).unwrap();
        ResolvedRoot {
            id: None,
            path,
            exists: true,
            watch_anchor: None,
            file: false,
        }
    }

    fn write(&self, relative: &str, text: &str) {
        fs::write(self.0.join(relative), text).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn declaration(from: &str, format: &str, fields: &str, expiry: &str) -> Credential {
    parse_manifest(&format!(
        r#"
[plugin]
api_version = 1
id = "example"
name = "Example"
version = "1.0.0"
kind = "agent"

[[credential]]
id = "login"
from = {from}
format = "{format}"
fields = {fields}
{expiry}
"#
    ))
    .unwrap()
    .credential
    .remove(0)
}

#[test]
fn candidate_order_platform_and_root_order() {
    let fixture = Fixture::new();
    let roots = [fixture.root("first"), fixture.root("second")];
    let env = fixture.env(OperatingSystem::Linux);
    fixture.write("other-os.txt", "fake-other-os");
    fixture.write("fallback.txt", "fake-path");
    fixture.write("second/login.txt", "fake-second");
    let credential = declaration(
        r#"[
            { path = "{home}/other-os.txt", os = "windows" },
            { keychain_service = "Example Agent" },
            { path = "{config}/missing.txt" },
            { root_file = "login.txt" },
            { path = "{home}/fallback.txt", os = "linux" },
        ]"#,
        "text",
        r#"{ token = "" }"#,
        "",
    );
    let read = || {
        read_credential(
            &credential,
            &roots,
            &env,
            &SystemCredentialReader,
            Timestamp::UNIX_EPOCH,
        )
    };
    assert_eq!(read().unwrap().get("token"), Some("fake-second"));
    fixture.write("first/login.txt", " \nfake-first\t");
    assert_eq!(read().unwrap().get("token"), Some("fake-first"));
    fs::remove_file(fixture.0.join("first/login.txt")).unwrap();
    fs::remove_file(fixture.0.join("second/login.txt")).unwrap();
    assert_eq!(read().unwrap().get("token"), Some("fake-path"));
}

#[test]
fn excluded_root_role_cannot_supply_credentials_but_a_shared_primary_can() {
    let fixture = Fixture::new();
    let env = fixture.env(OperatingSystem::Linux);
    let primary = fixture.root("primary");
    let storage = fixture.root("storage");
    let manifest = parse_manifest(
        r#"
[plugin]
api_version = 1
id = "example"
name = "Example"
version = "1.0.0"
kind = "agent"

[[root]]
path = "{home}/primary"

[[root]]
id = "storage"
path = "{home}/storage"

[[credential]]
id = "login"
from = [{ root_file = "login.txt", exclude_roots = ["storage"] }]
format = "text"
fields = { token = "" }
"#,
    )
    .unwrap();
    let read = |manual: &[plugin::UserRoot]| {
        let resolved = plugin::resolve_roots(&manifest.root, manual, &env).unwrap();
        assert!(resolved.errors.is_empty());
        read_credential(
            &manifest.credential[0],
            &resolved.roots,
            &env,
            &SystemCredentialReader,
            Timestamp::UNIX_EPOCH,
        )
    };
    fixture.write("storage/login.txt", "fake-secondary");
    assert_eq!(read(&[]).unwrap_err(), CredentialError::Missing);

    fixture.write("primary/login.txt", "fake-primary");
    let named = |path| plugin::UserRoot {
        id: Some("storage".into()),
        path,
    };
    assert_eq!(
        read(&[named(storage.path.clone())]).unwrap().get("token"),
        Some("fake-primary")
    );
    assert_eq!(
        read(&[named(primary.path)]).unwrap().get("token"),
        Some("fake-primary")
    );
    let ungrouped = plugin::UserRoot {
        id: None,
        path: storage.path,
    };
    assert_eq!(
        read(&[ungrouped]).unwrap().get("token"),
        Some("fake-secondary")
    );
}

#[test]
fn expiration_and_error_output_hide_values() {
    let fixture = Fixture::new();
    let env = fixture.env(OperatingSystem::Linux);
    let credential = declaration(
        r#"[{ path = "login.json" }]"#,
        "json",
        r#"{ token = "/token", account = "/account" }"#,
        r#"expires_at = { path = "/expires", time = "rfc3339" }"#,
    );
    let read = |now| read_credential(&credential, &[], &env, &SystemCredentialReader, now);
    let expiry = "2026-01-01T00:00:00Z".parse().unwrap();
    fixture.write(
        "login.json",
        r#"{"token":"fake-private-token","account":123456789012345678901,"expires":"2026-01-01T00:00:00Z"}"#,
    );
    let fields = read(Timestamp::UNIX_EPOCH).unwrap();
    assert_eq!(fields.get("account"), Some("123456789012345678901"));
    assert_eq!(fields.get("token"), Some("fake-private-token"));
    assert!(!format!("{fields:#?}").contains("fake-private-token"));
    let error = read(expiry).unwrap_err();
    assert_eq!(error, CredentialError::Expired);
    assert_eq!(
        QuotaErrorKind::from(error),
        QuotaErrorKind::CredentialExpired
    );

    fixture.write(
        "login.json",
        r#"{"token":"fake-private-token","account":123,"expires":"fake-invalid-date"}"#,
    );
    let error = read(Timestamp::UNIX_EPOCH).unwrap_err();
    assert_eq!(error, CredentialError::InvalidContent);
    assert!(!format!("{error} {error:?}").contains("fake-invalid-date"));
}

#[test]
fn incomplete_source_does_not_publish_partial_fields_or_use_next_candidate() {
    let fixture = Fixture::new();
    let env = fixture.env(OperatingSystem::Linux);
    fixture.write(
        "fallback.json",
        r#"{"primary":"fake-fallback","secondary":"fake-extra"}"#,
    );
    let credential = declaration(
        r#"[{ path = "login.json" }, { path = "fallback.json" }]"#,
        "json",
        r#"{ first = "/primary", second = "/secondary" }"#,
        "",
    );
    let read = || {
        read_credential(
            &credential,
            &[],
            &env,
            &SystemCredentialReader,
            Timestamp::UNIX_EPOCH,
        )
    };
    for document in [
        r#"{"primary":"fake-primary"}"#,
        r#"{"primary":"fake-primary","secondary":{"refresh_token":"fake-refresh"}}"#,
        r#"{"primary":"fake-primary","secondary":false}"#,
    ] {
        fixture.write("login.json", document);
        let error = read().unwrap_err();
        assert_eq!(error, CredentialError::Missing);
        assert_eq!(
            QuotaErrorKind::from(error),
            QuotaErrorKind::CredentialMissing
        );
    }
    fixture.write("login.json", r#"{"primary":"fake-partial"#);
    assert_eq!(read().unwrap_err(), CredentialError::InvalidContent);
    assert_eq!(
        fs::read_to_string(fixture.0.join("login.json")).unwrap(),
        r#"{"primary":"fake-partial"#
    );
    fixture.write(
        "login.json",
        r#"{"primary":"fake-primary","secondary":"fake-secondary"}"#,
    );
    assert_eq!(read().unwrap().get("second"), Some("fake-secondary"));
}

#[test]
fn refresh_pointer_and_structured_text_are_rejected() {
    let fixture = Fixture::new();
    let env = fixture.env(OperatingSystem::Linux);
    let read = |credential: &Credential| {
        read_credential(
            credential,
            &[],
            &env,
            &SystemCredentialReader,
            Timestamp::UNIX_EPOCH,
        )
    };
    let json = declaration(
        r#"[{ path = "login" }]"#,
        "json",
        r#"{ token = "/outer/ReFrEsH_token" }"#,
        "",
    );
    fixture.write("login", r#"{"outer":{"ReFrEsH_token":"fake-refresh"}}"#);
    assert_eq!(read(&json).unwrap_err(), CredentialError::InvalidSource);
    let text = declaration(r#"[{ path = "login" }]"#, "text", r#"{ token = "" }"#, "");
    for content in [
        r#" {"access":"fake-token","refresh":"fake-refresh"} "#,
        r#"["fake-refresh"]"#,
        &format!("{}0{}", "[".repeat(200), "]".repeat(200)),
    ] {
        fixture.write("login", content);
        assert_eq!(read(&text).unwrap_err(), CredentialError::InvalidContent);
    }
    fixture.write("login", &"x".repeat(1024 * 1024 + 1));
    assert_eq!(read(&text).unwrap_err(), CredentialError::InvalidContent);
}

#[test]
fn relative_path_cannot_escape_root() {
    let fixture = Fixture::new();
    let roots = [fixture.root("active")];
    let env = fixture.env(OperatingSystem::Linux);
    fixture.write("escape.txt", "fake-outside");
    fixture.write("fallback.txt", "fake-fallback");
    let credential = declaration(
        r#"[{ root_file = "../escape.txt" }, { path = "fallback.txt" }]"#,
        "text",
        r#"{ token = "" }"#,
        "",
    );
    assert_eq!(
        read_credential(
            &credential,
            &roots,
            &env,
            &SystemCredentialReader,
            Timestamp::UNIX_EPOCH
        )
        .unwrap_err(),
        CredentialError::InvalidSource
    );
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_expand_the_access_declaration() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let roots = [fixture.root("active")];
    let env = fixture.env(OperatingSystem::Linux);
    fixture.write("outside.txt", "fake-outside");
    symlink("../outside.txt", fixture.0.join("active/link.txt")).unwrap();
    symlink("outside.txt", fixture.0.join("alias.txt")).unwrap();
    for from in [
        r#"[{ root_file = "link.txt" }]"#,
        r#"[{ path = "alias.txt" }]"#,
    ] {
        let credential = declaration(from, "text", r#"{ token = "" }"#, "");
        assert_eq!(
            read_credential(
                &credential,
                &roots,
                &env,
                &SystemCredentialReader,
                Timestamp::UNIX_EPOCH
            )
            .unwrap_err(),
            CredentialError::InvalidSource
        );
    }
}

#[test]
fn simultaneous_reads_and_repeated_queries_share_no_credential_state() {
    let fixture = Fixture::new();
    let env = fixture.env(OperatingSystem::Linux);
    let credential = declaration(r#"[{ path = "login" }]"#, "text", r#"{ token = "" }"#, "");
    fixture.write("login", "fake-before");
    let read = || {
        read_credential(
            &credential,
            &[],
            &env,
            &SystemCredentialReader,
            Timestamp::UNIX_EPOCH,
        )
    };
    let previous = std::thread::scope(|scope| {
        let first = scope.spawn(read);
        let second = scope.spawn(read);
        assert_eq!(
            first.join().unwrap().unwrap().get("token"),
            Some("fake-before")
        );
        second.join().unwrap().unwrap()
    });
    fixture.write("login", "fake-after");
    assert_eq!(read().unwrap().get("token"), Some("fake-after"));
    assert_eq!(previous.get("token"), Some("fake-before"));
}

#[test]
fn keychain_absence_allows_fallback_but_read_failure_stops() {
    struct Mock(Result<Option<Vec<u8>>, CredentialError>);

    impl CredentialReader for Mock {
        fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, CredentialError> {
            SystemCredentialReader.read_file(path)
        }

        fn read_keychain(
            &self,
            service: &str,
            account: Option<&str>,
        ) -> Result<Option<Vec<u8>>, CredentialError> {
            assert_eq!(service, "Example Agent");
            assert_eq!(account, None);
            self.0.clone()
        }
    }

    let fixture = Fixture::new();
    let env = fixture.env(OperatingSystem::Macos);
    fixture.write("fallback.txt", "fake-file");
    let credential = declaration(
        r#"[{ keychain_service = "Example Agent" }, { path = "fallback.txt" }]"#,
        "text",
        r#"{ token = "" }"#,
        "",
    );
    let read =
        |result| read_credential(&credential, &[], &env, &Mock(result), Timestamp::UNIX_EPOCH);
    assert_eq!(read(Ok(None)).unwrap().get("token"), Some("fake-file"));
    assert_eq!(
        read(Ok(Some(b"fake-keychain".to_vec())))
            .unwrap()
            .get("token"),
        Some("fake-keychain")
    );
    assert_eq!(
        read(Err(CredentialError::Read)).unwrap_err(),
        CredentialError::Read
    );
}
