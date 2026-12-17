use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use americasm_installer::{
    ASI_FILENAME, ASI_SIDECAR_FILENAME, DATA_MP_SUBDIR, ENABLED_MARKER_FILENAME,
    GITHUB_API_ALLOWED_HOSTS, GITHUB_ASSET_ALLOWED_HOSTS, INSTALL_RECEIPT_FILENAME, InstallRequest,
    InstallerError, MODS_SUBDIR, SETUP_EXE_FILENAME, SIGNATURES_TOML_FILENAME, SP_DATA_SUBDIR,
    StagedUpdatePayload, VERSION_FILENAME, apply_verified_staged_update, check_update_from_url,
    cleanup_stale_old_files, compare_semver, hash_directory_tree_blake3, inspect_install,
    install_verified, parse_github_release_json, read_installed_version, uninstall,
    validate_allowed_https_url,
};
use americasm_proto::{
    PlayerIdentity, encode_ed25519_pubkey_hex, sign_asi_bytes, verify_asi_file_with_sidecar,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn setup_metadata_and_release_tag_match_the_workspace() {
    let version = env!("CARGO_PKG_VERSION");
    let windows = format!("{version}.0");
    let numeric = windows.replace('.', ",");
    let manifest = include_str!("../assets/americasm-setup.manifest");
    let resource = include_str!("../assets/americasm-setup.rc");
    let expected_manifest = format!("version=\"{windows}\"");
    assert!(manifest.lines().any(|line| line.trim() == expected_manifest));
    for field in ["FILEVERSION", "PRODUCTVERSION"] {
        let expected = format!("{field} {numeric}");
        assert!(
            resource.lines().any(|line| line.trim() == expected),
            "{expected}"
        );
    }
    for field in ["FileVersion", "ProductVersion"] {
        let expected = format!(r#"VALUE "{field}", "{windows}\0""#);
        assert!(
            resource.lines().any(|line| line.trim() == expected),
            "{expected}"
        );
    }
    // The Windows release job runs this suite before signing the assets.
    if std::env::var("GITHUB_REF_TYPE").as_deref() == Ok("tag") {
        assert_eq!(
            std::env::var("GITHUB_REF_NAME").expect("release tag name"),
            format!("v{version}"),
            "release tag must match the signed version"
        );
    }
}

fn fresh_temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "americasm_installer_{label}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// A release's signature profile and its signature, in `dir` (every release has one).
fn write_signed_profile(dir: &Path, signer: &PlayerIdentity, version: &str) {
    let toml = format!("[signatures]\nversion = \"{version}\"\n");
    fs::write(dir.join("americasm-signatures.toml"), &toml).unwrap();
    sign_asi_bytes(
        toml.as_bytes(),
        "americasm-signatures.toml",
        version,
        signer,
    )
    .unwrap()
    .save_json(&dir.join("americasm-signatures.toml.sig.json"))
    .unwrap();
}

fn seed_sp_data_dir(target: &Path) -> String {
    let sp_data = target.join(SP_DATA_SUBDIR);
    fs::create_dir_all(sp_data.join("saves")).unwrap();
    fs::write(
        sp_data.join("campaign.bin"),
        b"SINGLEPLAYER-CAMPAIGN-DATA-0123456789",
    )
    .unwrap();
    fs::write(
        sp_data.join("saves").join("slot1.sav"),
        b"SP-SAVE-SLOT-1-DO-NOT-TOUCH",
    )
    .unwrap();
    hash_directory_tree_blake3(&sp_data).expect("hash sp data")
}

#[test]
fn valid_verified_install_preserves_sp_data_blake3_and_clean_uninstall() {
    let root = fresh_temp_dir("valid_install");
    let staging = root.join("release");
    let target = root.join("host_runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();

    // Seed singleplayer data/ and capture its cryptographic BLAKE3 tree hash.
    let sp_hash_before = seed_sp_data_dir(&target);

    // Also add an unrelated user mod in mods/ to prove uninstall preserves other mods.
    fs::create_dir_all(target.join(MODS_SUBDIR)).unwrap();
    fs::write(
        target.join(MODS_SUBDIR).join("user_camera.asi"),
        b"USER-MOD",
    )
    .unwrap();

    // Sign a mock release binary with Ed25519 + BLAKE3.
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let asi_bytes = b"MZ\x90\x00AMERICASM-VERIFIED-TEST-MODULE-PAYLOAD-V1";
    let asi_src = staging.join(ASI_FILENAME);
    let sig_src = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&asi_src, asi_bytes).unwrap();
    let sig = sign_asi_bytes(asi_bytes, ASI_FILENAME, "0.2.0", &signer).unwrap();
    sig.save_json(&sig_src).unwrap();
    write_signed_profile(&staging, &signer, "0.2.0");

    // 1. Verified install succeeds.
    let receipt = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: asi_src,
        sig_path: sig_src,
        expected_pubkey_hex: pubkey_hex.clone(),
        expected_version: Some("0.2.0".to_owned()),
    })
    .expect("verified install must succeed");

    assert_eq!(receipt.version, "0.2.0");
    assert_eq!(receipt.filename, ASI_FILENAME);
    assert!(receipt.installed_asi_path.is_file());
    assert!(receipt.installed_sig_path.is_file());
    assert!(receipt.marker_path.is_file());
    assert!(receipt.data_mp_dir.is_dir());
    assert!(receipt.data_mp_dir.join(INSTALL_RECEIPT_FILENAME).is_file());

    // Installed artifact re-verifies cleanly via americasm_proto::verify_asi_file_with_sidecar.
    let verified_sig = verify_asi_file_with_sidecar(
        &receipt.installed_asi_path,
        Some(&receipt.installed_sig_path),
        Some("0.2.0"),
        &signer.verifying_key_bytes(),
    )
    .expect("installed .asi must pass strict Ed25519 verification");
    assert_eq!(verified_sig.version, "0.2.0");

    // Status check confirms healthy verified install.
    let status = inspect_install(&target, Some(&pubkey_hex)).unwrap();
    assert!(status.installed);
    assert!(status.marker_present);
    assert!(status.data_mp_present);
    assert!(status.sp_data_present);
    assert_eq!(status.version.as_deref(), Some("0.2.0"));
    assert_eq!(status.signature_valid, Some(true));

    // SP data/ BLAKE3 tree hash is IDENTICAL after install!
    let sp_hash_after_install = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(
        sp_hash_before, sp_hash_after_install,
        "SP data/ MUST NEVER be modified by installer"
    );

    // 2. Clean uninstall removes AmericasM files, preserves user_camera.asi, and leaves SP data/ untouched.
    let report = uninstall(&target, true).expect("uninstall must succeed");
    assert!(report.removed_asi);
    assert!(report.removed_sig);
    assert!(report.removed_marker);
    assert!(report.removed_data_mp);
    assert!(
        !report.removed_empty_mods_dir,
        "mods/ still holds user_camera.asi"
    );
    assert!(!target.join(MODS_SUBDIR).join(ASI_FILENAME).exists());
    assert!(!target.join(ENABLED_MARKER_FILENAME).exists());
    assert!(!target.join(DATA_MP_SUBDIR).exists());
    assert!(target.join(MODS_SUBDIR).join("user_camera.asi").is_file());

    let sp_hash_after_uninstall = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(
        sp_hash_before, sp_hash_after_uninstall,
        "SP data/ MUST NEVER be modified by uninstall"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn tampered_asi_wrong_pubkey_and_wrong_version_rejected_before_any_write() {
    let root = fresh_temp_dir("tamper_reject");
    let staging = root.join("release");
    let target = root.join("host_runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let sp_hash_before = seed_sp_data_dir(&target);

    let signer = PlayerIdentity::generate().unwrap();
    let other_key = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let wrong_pubkey_hex = encode_ed25519_pubkey_hex(&other_key.verifying_key_bytes());

    let orig_bytes = b"MZ\x90\x00LEGIT-SIGNED-BINARY-CONTENT";
    let mut tampered_bytes = orig_bytes.to_vec();
    tampered_bytes[12] ^= 0x01; // 1-bit flip!

    let legit_asi = staging.join("legit.asi");
    let tampered_asi = staging.join("tampered.asi");
    let sig_path = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&legit_asi, orig_bytes).unwrap();
    fs::write(&tampered_asi, &tampered_bytes).unwrap();
    let sig = sign_asi_bytes(orig_bytes, ASI_FILENAME, "0.2.0", &signer).unwrap();
    sig.save_json(&sig_path).unwrap();

    // 1. 1-bit tampered .asi -> rejected!
    let err = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: tampered_asi,
        sig_path: sig_path.clone(),
        expected_pubkey_hex: pubkey_hex.clone(),
        expected_version: None,
    })
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));

    // 2. Wrong expected public key -> rejected!
    let err = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: legit_asi.clone(),
        sig_path: sig_path.clone(),
        expected_pubkey_hex: wrong_pubkey_hex,
        expected_version: None,
    })
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));

    // 3. Wrong pinned version -> rejected!
    let err = install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: legit_asi,
        sig_path,
        expected_pubkey_hex: pubkey_hex,
        expected_version: Some("0.9.9".to_owned()),
    })
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));

    // ZERO artifacts were created inside target_dir on any failed attempt!
    assert!(!target.join(MODS_SUBDIR).exists());
    assert!(!target.join(ENABLED_MARKER_FILENAME).exists());
    assert!(!target.join(DATA_MP_SUBDIR).exists());
    let sp_hash_after = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_update_from_http_manifest_enforces_pubkey_and_semver() {
    let signer = PlayerIdentity::generate().unwrap();
    let wrong_signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let wrong_pubkey_hex = encode_ed25519_pubkey_hex(&wrong_signer.verifying_key_bytes());

    let sig = sign_asi_bytes(b"NEW-RELEASE-BYTES", ASI_FILENAME, "0.3.1", &signer).unwrap();
    let manifest_json = format!(
        r#"{{"version":"{}","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}","download_url":"https://releases.americasm.example/0.3.1/americasm.asi"}}"#,
        sig.version, sig.filename, sig.blake3_hex, sig.signer_pubkey_hex, sig.signature_hex
    );

    // Serve manifest over local HTTP/1.1 listener (accepts 3 requests).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock manifest server");
    let addr = listener.local_addr().unwrap();
    let body_clone = manifest_json.clone();
    let srv = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_clone.len(),
                body_clone
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let url = format!("http://{addr}/latest.json");

    // 1. Newer version available (0.3.1 > 0.2.0) with matching pinned pubkey
    let res = check_update_from_url(&url, "0.2.0", Some(&pubkey_hex)).unwrap();
    assert!(res.update_available);
    assert_eq!(res.latest_version, "0.3.1");
    assert_eq!(res.manifest.blake3_hex, sig.blake3_hex);

    // 2. Already up-to-date (0.3.1 == 0.3.1)
    let res_same = check_update_from_url(&url, "0.3.1", Some(&pubkey_hex)).unwrap();
    assert!(!res_same.update_available);

    // 3. Mismatched pinned pubkey -> rejected!
    let err = check_update_from_url(&url, "0.2.0", Some(&wrong_pubkey_hex)).unwrap_err();
    assert!(matches!(err, InstallerError::Manifest(_)));

    srv.join().unwrap();

    // Semver ordering sanity checks
    assert_eq!(
        compare_semver("1.0.0", "0.9.9"),
        std::cmp::Ordering::Greater
    );
    assert_eq!(compare_semver("v0.2.0", "0.2.0"), std::cmp::Ordering::Equal);
    assert_eq!(
        compare_semver("0.2.0-rc1", "0.2.0"),
        std::cmp::Ordering::Less
    );
}

#[test]
fn cli_binary_install_status_and_uninstall_end_to_end() {
    let root = fresh_temp_dir("cli_e2e");
    let staging = root.join("pkg");
    let target = root.join("runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let sp_hash_before = seed_sp_data_dir(&target);

    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let payload = b"MZ\x90\x00CLI-E2E-SIGNED-MODULE";
    let asi_src = staging.join(ASI_FILENAME);
    let sig_src = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&asi_src, payload).unwrap();
    sign_asi_bytes(payload, ASI_FILENAME, "0.4.0", &signer)
        .unwrap()
        .save_json(&sig_src)
        .unwrap();
    write_signed_profile(&staging, &signer, "0.4.0");

    let exe = env!("CARGO_BIN_EXE_AmericasM-Setup");
    // Keep the run off this PC's real settings: no `americasm://` registration pointing at the
    // temporary folder, and per-user AmericasM files go to the test folder.
    let profile = root.join("profile");
    fs::create_dir_all(&profile).unwrap();
    let sandboxed = |args: &[&str]| {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .env(americasm_installer::SKIP_URL_PROTOCOL_ENV, "1")
            .env("LOCALAPPDATA", &profile)
            .env("APPDATA", &profile);
        cmd
    };

    // Install via CLI
    let out = sandboxed(&[
        "install",
        "--target",
        target.to_str().unwrap(),
        "--asi",
        asi_src.to_str().unwrap(),
        "--sig",
        sig_src.to_str().unwrap(),
        "--pubkey",
        &pubkey_hex,
    ])
    .output()
    .expect("run install");
    assert!(
        out.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("AmericasM 0.4.0 is installed and checked.")
    );

    // Status via CLI
    let st = sandboxed(&[
        "status",
        "--target",
        target.to_str().unwrap(),
        "--pubkey",
        &pubkey_hex,
    ])
    .output()
    .expect("run status");
    assert!(st.status.success());
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("Installed:          true"));
    assert!(st_out.contains("Signature valid:    true"));
    assert!(st_out.contains("Launch check:       ok"), "{st_out}");

    // Uninstall via CLI
    let un = sandboxed(&[
        "uninstall",
        "--target",
        target.to_str().unwrap(),
        "--purge-data-mp",
    ])
    .output()
    .expect("run uninstall");
    assert!(un.status.success());
    assert!(!target.join(MODS_SUBDIR).exists());
    assert!(!target.join(ENABLED_MARKER_FILENAME).exists());
    assert!(!target.join(DATA_MP_SUBDIR).exists());

    let sp_hash_after = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sec18_update_manifest_forged_signature_crlf_and_file_url_rejected() {
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let sig = sign_asi_bytes(b"LEGIT-RELEASE", ASI_FILENAME, "0.3.1", &signer).unwrap();

    // 1. Tampered version with same signer_pubkey_hex and stale signature_hex MUST fail cryptographic verify!
    let forged_manifest = format!(
        r#"{{"version":"9.9.9","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}","download_url":"https://evil.tld/americasm.asi"}}"#,
        sig.filename, sig.blake3_hex, sig.signer_pubkey_hex, sig.signature_hex
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req_buf = [0u8; 512];
        let _ = stream.read(&mut req_buf);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            forged_manifest.len(),
            forged_manifest
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    let err = check_update_from_url(
        &format!("http://{addr}/latest.json"),
        "0.2.0",
        Some(&pubkey_hex),
    )
    .unwrap_err();
    srv.join().unwrap();
    assert!(
        matches!(err, InstallerError::SignatureVerification(_)),
        "expected SignatureVerification for forged manifest, got {err:?}"
    );

    // 2. Host CRLF injection and file:// scheme MUST be rejected!
    assert!(matches!(
        check_update_from_url(
            "http://127.0.0.1:80\r\nX-Inject: 1/latest.json",
            "0.2.0",
            None
        ),
        Err(InstallerError::Manifest(_))
    ));
    assert!(matches!(
        check_update_from_url("file:///C:/Windows/win.ini", "0.2.0", None),
        Err(InstallerError::Manifest(_))
    ));

    // 3. Explicit local file check succeeds ONLY when cryptographically signed!
    let dir = fresh_temp_dir("sec18_local_manifest");
    let local_manifest = dir.join("latest.json");
    let valid_json = format!(
        r#"{{"version":"{}","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}"}}"#,
        sig.version, sig.filename, sig.blake3_hex, sig.signer_pubkey_hex, sig.signature_hex
    );
    fs::write(&local_manifest, &valid_json).unwrap();
    let res = americasm_installer::check_update_from_local_file(
        &local_manifest,
        "0.2.0",
        Some(&pubkey_hex),
    )
    .expect("signed local manifest verifies");
    assert!(res.update_available);
    assert_eq!(res.latest_version, "0.3.1");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn auto_updater_semver_https_allowlist_and_github_release_json_parser() {
    // 1. SemVer ordering (`1.0.0 < 1.0.1 < 1.1.0`, leading `v`, prereleases).
    assert_eq!(compare_semver("1.0.0", "1.0.1"), std::cmp::Ordering::Less);
    assert_eq!(compare_semver("1.0.1", "1.1.0"), std::cmp::Ordering::Less);
    assert_eq!(
        compare_semver("v1.1.0", "1.0.1"),
        std::cmp::Ordering::Greater
    );
    assert_eq!(compare_semver("v1.1.0", "1.1.0"), std::cmp::Ordering::Equal);

    // 2. Strict HTTPS download host allowlist accepts GitHub HTTPS hosts ONLY.
    assert!(
        validate_allowed_https_url(
            "https://api.github.com/repos/Vonsek/AmericasM/releases/latest",
            GITHUB_API_ALLOWED_HOSTS
        )
        .is_ok()
    );
    assert!(
        validate_allowed_https_url(
            "https://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi",
            GITHUB_ASSET_ALLOWED_HOSTS
        )
        .is_ok()
    );
    assert!(
        validate_allowed_https_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123?sig=abc",
            GITHUB_ASSET_ALLOWED_HOSTS
        )
        .is_ok()
    );
    assert!(
        validate_allowed_https_url(
            "https://release-assets.githubusercontent.com/assets/americasm.asi",
            GITHUB_ASSET_ALLOWED_HOSTS
        )
        .is_ok()
    );

    // Rejects HTTP downgrade, evil lookalike domains, userinfo spoofing, CRLF, and file://!
    for bad in [
        "http://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi",
        "https://evil.example/americasm.asi",
        "https://github.com.evil.example/americasm.asi",
        "https://evil-github.com/americasm.asi",
        "https://github.com@evil.example/americasm.asi",
        "https://github.com/ok\r\nX-Inject: 1",
        "file:///C:/Windows/win.ini",
    ] {
        assert!(
            validate_allowed_https_url(bad, GITHUB_ASSET_ALLOWED_HOSTS).is_err(),
            "URL must be rejected by strict allowlist: {bad}"
        );
    }

    // 3. GitHub Releases API JSON parser extracts `tag_name`, clean `version`, and assets cleanly.
    let gh_json = r#"{
        "id": 999123,
        "tag_name": "v1.1.0",
        "draft": false,
        "prerelease": false,
        "author": { "login": "Vonsek", "id": 42, "site_admin": false },
        "body": "AmericasM 1.1.0\n- Signed auto-updater",
        "assets": [
            {
                "id": 1,
                "name": "americasm.asi",
                "size": 123456,
                "uploader": { "login": "github-actions[bot]" },
                "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi"
            },
            {
                "id": 2,
                "name": "americasm.asi.sig.json",
                "size": 512,
                "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi.sig.json"
            }
        ]
    }"#;
    let rel = parse_github_release_json(gh_json).expect("parse github release json");
    assert_eq!(rel.tag_name, "v1.1.0");
    assert_eq!(rel.version, "1.1.0");
    assert_eq!(rel.assets.len(), 2);
    assert_eq!(rel.assets[0].name, "americasm.asi");
    assert_eq!(
        rel.assets[1].browser_download_url,
        "https://github.com/Vonsek/AmericasM/releases/download/v1.1.0/americasm.asi.sig.json"
    );
}

#[test]
fn auto_updater_ed25519_tamper_rejection_atomic_upgrade_and_sp_isolation() {
    let root = fresh_temp_dir("signed_upgrade");
    let staging = root.join("v100");
    let target = root.join("host_runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let sp_hash_before = seed_sp_data_dir(&target);

    let signer = PlayerIdentity::generate().unwrap();
    let rogue = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());

    // 1. Seed v1.0.0 verified install + stale `.old` artifact from a previous update.
    let v1_bytes = b"MZ\x90\x00AMERICASM-V1-0-0-PAYLOAD";
    let v1_asi = staging.join(ASI_FILENAME);
    let v1_sig = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&v1_asi, v1_bytes).unwrap();
    sign_asi_bytes(v1_bytes, ASI_FILENAME, "1.0.0", &signer)
        .unwrap()
        .save_json(&v1_sig)
        .unwrap();
    write_signed_profile(&staging, &signer, "1.0.0");
    install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: v1_asi,
        sig_path: v1_sig,
        expected_pubkey_hex: pubkey_hex.clone(),
        expected_version: Some("1.0.0".to_owned()),
    })
    .expect("initial v1.0.0 install");
    assert_eq!(read_installed_version(&target), "1.0.0");

    // Plant a stale `.old` file and confirm cleanup removes it without touching SP `data/`.
    let stale_old = target.join(MODS_SUBDIR).join("americasm.asi.old");
    fs::write(&stale_old, b"STALE-OLD-BINARY").unwrap();
    assert_eq!(cleanup_stale_old_files(&target).unwrap(), 1);
    assert!(!stale_old.exists());

    // 2. Prepare signed v1.1.0 payload (ASI + signatures.toml + Setup.exe).
    let v2_asi = b"MZ\x90\x00AMERICASM-V1-1-0-UPGRADED-PAYLOAD";
    let v2_toml = b"[signatures]\nversion = \"1.1.0\"\n";
    let v2_exe = b"MZ\x90\x00AMERICASM-SETUP-V1-1-0";
    let v2_asi_sig = sign_asi_bytes(v2_asi, "americasm.asi", "1.1.0", &signer)
        .unwrap()
        .to_json();
    let v2_toml_sig = sign_asi_bytes(v2_toml, SIGNATURES_TOML_FILENAME, "1.1.0", &signer)
        .unwrap()
        .to_json();
    let v2_exe_sig = sign_asi_bytes(v2_exe, SETUP_EXE_FILENAME, "1.1.0", &signer)
        .unwrap()
        .to_json();

    // 2a. Tampered ASI (1-bit flip) -> rejected, v1.0.0 install remains 100% intact!
    let mut bad_asi = v2_asi.to_vec();
    bad_asi[5] ^= 0x80;
    let err = apply_verified_staged_update(
        &target,
        &StagedUpdatePayload {
            version: "1.1.0".to_owned(),
            asi_asset_name: "americasm.asi".to_owned(),
            asi_bytes: bad_asi,
            asi_sig_json: v2_asi_sig.clone(),
            signatures_toml: Some((v2_toml.to_vec(), v2_toml_sig.clone())),
            setup_exe: None,
            load_proxy: None,
        },
        &pubkey_hex,
    )
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));
    assert_eq!(read_installed_version(&target), "1.0.0");
    assert_eq!(
        fs::read(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        v1_bytes
    );

    // 2b. Tampered signatures.toml signed by rogue key -> rejected BEFORE touching ASI!
    let rogue_toml_sig = sign_asi_bytes(v2_toml, SIGNATURES_TOML_FILENAME, "1.1.0", &rogue)
        .unwrap()
        .to_json();
    let err = apply_verified_staged_update(
        &target,
        &StagedUpdatePayload {
            version: "1.1.0".to_owned(),
            asi_asset_name: "americasm.asi".to_owned(),
            asi_bytes: v2_asi.to_vec(),
            asi_sig_json: v2_asi_sig.clone(),
            signatures_toml: Some((v2_toml.to_vec(), rogue_toml_sig)),
            setup_exe: None,
            load_proxy: None,
        },
        &pubkey_hex,
    )
    .unwrap_err();
    assert!(matches!(err, InstallerError::SignatureVerification(_)));
    assert_eq!(read_installed_version(&target), "1.0.0");
    assert_eq!(
        fs::read(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        v1_bytes
    );
    // The installed (v1.0.0) profile is untouched.
    assert_ne!(
        fs::read(target.join(SIGNATURES_TOML_FILENAME)).unwrap(),
        v2_toml
    );

    // 3. Valid signed v1.1.0 upgrade swaps all 3 artifacts cleanly and updates americasm_version.txt!
    let report = apply_verified_staged_update(
        &target,
        &StagedUpdatePayload {
            version: "1.1.0".to_owned(),
            asi_asset_name: "americasm.asi".to_owned(),
            asi_bytes: v2_asi.to_vec(),
            asi_sig_json: v2_asi_sig,
            signatures_toml: Some((v2_toml.to_vec(), v2_toml_sig)),
            setup_exe: Some((v2_exe.to_vec(), v2_exe_sig)),
            load_proxy: None,
        },
        &pubkey_hex,
    )
    .expect("valid signed upgrade must succeed");
    assert_eq!(report.previous_version, "1.0.0");
    assert_eq!(report.installed_version, "1.1.0");
    assert!(report.updated_asi);
    assert!(report.updated_signatures_toml);
    assert!(report.updated_setup_exe);
    assert_eq!(read_installed_version(&target), "1.1.0");
    assert_eq!(
        fs::read(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        v2_asi
    );
    assert_eq!(
        fs::read(target.join(SIGNATURES_TOML_FILENAME)).unwrap(),
        v2_toml
    );
    // The release's Setup is kept as the program players start.
    assert_eq!(
        fs::read(target.join(americasm_installer::PROGRAM_EXE_FILENAME)).unwrap(),
        v2_exe
    );
    assert!(!target.join(SETUP_EXE_FILENAME).exists());
    assert_eq!(
        fs::read_to_string(target.join(VERSION_FILENAME))
            .unwrap()
            .trim(),
        "1.1.0"
    );

    // Singleplayer `data/` remains 100% untouched!
    let sp_hash_after = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn atomic_staging_rollback_restores_previous_files_on_failure() {
    let root = fresh_temp_dir("staging_rollback");
    let target = root.join("runtime");
    fs::create_dir_all(target.join(MODS_SUBDIR)).unwrap();

    let asi_dest = target.join(MODS_SUBDIR).join(ASI_FILENAME);
    let blocked_dest = target.join("blocked_dir_conflict");
    fs::write(&asi_dest, b"ORIGINAL-V1-BINARY").unwrap();
    // Create a non-empty directory at `blocked_dest` so renaming a file onto it fails deterministically!
    fs::create_dir_all(blocked_dest.join("nested")).unwrap();
    fs::write(blocked_dest.join("nested").join("keep"), b"x").unwrap();

    let plan = vec![
        (asi_dest.clone(), b"NEW-V2-BINARY".to_vec(), true),
        (blocked_dest.clone(), b"CANNOT-REPLACE-DIR".to_vec(), false),
    ];
    assert!(
        americasm_installer::updater::apply_transactional_swaps_for_test(&plan).is_err(),
        "swap onto non-empty directory must fail and trigger rollback"
    );
    // The already-swapped first file MUST be cleanly restored to its original v1 bytes!
    assert_eq!(
        fs::read(&asi_dest).unwrap(),
        b"ORIGINAL-V1-BINARY",
        "atomic rollback must restore previously swapped files on error"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn zero_cli_locator_persists_path_validates_shallow_candidates_launcher_and_default_pubkey() {
    use americasm_installer::{
        LAUNCHER_CMD_FILENAME, OFFICIAL_RELEASE_PUBKEY_HEX, is_likely_host_runtime_dir,
        load_saved_install_path, resolve_release_pubkey, save_install_path,
        scan_shallow_candidates, write_launcher_script,
    };

    // 1. Built-in pinned release public key fallback & CLI override validation.
    let default_pk = resolve_release_pubkey(None).expect("built-in official pubkey must be valid");
    assert_eq!(default_pk, OFFICIAL_RELEASE_PUBKEY_HEX);
    assert_eq!(default_pk.len(), 64);

    let custom_key = PlayerIdentity::generate().unwrap();
    let custom_hex = encode_ed25519_pubkey_hex(&custom_key.verifying_key_bytes());
    assert_eq!(
        resolve_release_pubkey(Some(&custom_hex.to_ascii_uppercase())).unwrap(),
        custom_hex
    );
    assert!(resolve_release_pubkey(Some("not-valid-hex")).is_err());

    // 2. Remembered install path persistence (`install_path.txt`) & missing-dir safety.
    let root = fresh_temp_dir("locator");
    let state_file = root.join("AmericasM").join("install_path.txt");
    let build_dir = root.join("LarpBuild");
    let empty_dir = root.join("EmptyFolder");
    let deep_dir = root.join("Container").join("TooDeep").join("HiddenBuild");
    fs::create_dir_all(build_dir.join("bin")).unwrap();
    fs::create_dir_all(build_dir.join("data")).unwrap();
    fs::write(build_dir.join("bin").join("larp.exe"), b"MZ").unwrap();
    fs::write(build_dir.join("data").join("sp_save.bin"), b"SP-SAVE").unwrap();
    fs::create_dir_all(&empty_dir).unwrap();
    fs::create_dir_all(deep_dir.join("mods")).unwrap();
    fs::write(deep_dir.join("host.exe"), b"MZ").unwrap();

    save_install_path(&state_file, &build_dir).expect("save install_path.txt");
    assert_eq!(
        load_saved_install_path(&state_file).as_deref(),
        Some(build_dir.as_path())
    );

    // 3. Shallow candidate detection finds `build_dir` at depth 1, ignores empty & depth > 1!
    assert!(is_likely_host_runtime_dir(&build_dir));
    assert!(!is_likely_host_runtime_dir(&empty_dir));
    let found = scan_shallow_candidates(std::slice::from_ref(&root));
    assert!(
        found.contains(&build_dir),
        "shallow scan must detect valid top-level host build dir"
    );
    assert!(!found.contains(&empty_dir));
    assert!(
        !found.contains(&deep_dir),
        "bounded shallow scan must NOT recurse deeply"
    );

    // 4. `Play-AmericasM.cmd` + `bin/launch-americasm.ps1` isolate MP in `data-mp/` and NEVER invoke SP `launch.ps1`!
    fs::create_dir_all(build_dir.join("bin")).unwrap();
    let launcher = write_launcher_script(&build_dir).expect("write Play-AmericasM.cmd");
    assert_eq!(launcher, build_dir.join(LAUNCHER_CMD_FILENAME));
    let cmd_text = fs::read_to_string(&launcher).expect("read Play-AmericasM.cmd");
    assert!(cmd_text.contains("CTA_MP=1"));
    assert!(cmd_text.contains("AmericasM-Setup.exe"));
    assert!(cmd_text.contains("launch-americasm.ps1"));
    assert!(
        !cmd_text.contains("bin\\launch.ps1"),
        "Play-AmericasM.cmd must NEVER fall back to singleplayer bin\\launch.ps1"
    );
    let ps1_text = fs::read_to_string(build_dir.join("bin").join("launch-americasm.ps1"))
        .expect("read bin/launch-americasm.ps1");
    assert!(ps1_text.contains("Join-Path $here 'data-mp'"));
    assert_eq!(
        fs::read(build_dir.join("data").join("sp_save.bin")).unwrap(),
        b"SP-SAVE",
        "singleplayer data/ must remain 100% untouched"
    );

    // Missing saved directory returns None cleanly.
    fs::remove_dir_all(&build_dir).unwrap();
    assert_eq!(load_saved_install_path(&state_file), None);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn wizard_state_machine_transitions_validation_and_existing_install_mode() {
    use americasm_installer::{
        FolderValidation, WizardAction, WizardMode, WizardOutcome, WizardPage, WizardState,
        validate_install_folder,
    };

    let root = fresh_temp_dir("wizard_sm");
    let valid_dir = root.join("LarpGame");
    let custom_dir = root.join("CustomFolder");
    fs::create_dir_all(valid_dir.join("bin")).unwrap();
    fs::create_dir_all(valid_dir.join("data")).unwrap();
    fs::write(valid_dir.join("bin").join("larp.exe"), b"MZ").unwrap();
    fs::write(valid_dir.join("game-dir.txt"), "K:\\Game\n").unwrap();
    fs::create_dir_all(&custom_dir).unwrap();

    // 1. Fresh install state starts on Welcome, rejects SP `data/` folder explicitly!
    assert!(matches!(
        validate_install_folder(&valid_dir.join("data")),
        FolderValidation::Invalid { .. }
    ));
    assert!(matches!(
        validate_install_folder(&custom_dir),
        FolderValidation::NeedsAttention { .. }
    ));
    assert!(matches!(
        validate_install_folder(&valid_dir),
        FolderValidation::Valid {
            has_larp_exe: true,
            has_game_dir_txt: true,
            existing_version: None,
            ..
        }
    ));

    let mut sm = WizardState::new(None, vec![valid_dir.clone()]);
    assert_eq!(sm.page, WizardPage::Welcome);
    assert_eq!(sm.mode, WizardMode::FreshInstall);
    assert_eq!(sm.action, WizardAction::Install);
    assert!(!sm.can_go_back());
    assert!(sm.can_go_next());
    assert!(sm.options.create_desktop_shortcut);
    assert!(sm.options.create_start_menu_shortcut);
    assert!(sm.options.auto_update_on_launch);

    // Welcome -> InstallFolder -> Options -> Progress
    assert!(!sm.advance());
    assert_eq!(sm.page, WizardPage::InstallFolder);
    assert!(sm.can_go_back());
    assert!(!sm.advance());
    assert_eq!(sm.page, WizardPage::Options);
    assert!(sm.back());
    assert_eq!(sm.page, WizardPage::InstallFolder);
    assert!(!sm.advance());
    assert_eq!(sm.page, WizardPage::Options);

    // Entering Progress returns true to trigger background worker and disables back/next.
    assert!(sm.advance());
    assert_eq!(sm.page, WizardPage::Progress);
    assert!(sm.operation_running);
    assert!(!sm.can_go_back());
    assert!(!sm.can_go_next());

    sm.push_progress(50, "Downloading americasm.asi...");
    assert_eq!(sm.progress_pct, 50);
    assert_eq!(sm.log_lines.len(), 1);

    // Failure allows stepping back to Options.
    sm.finish(WizardOutcome::Failed {
        message: "network timeout".to_owned(),
    });
    assert_eq!(sm.page, WizardPage::Complete);
    assert!(!sm.operation_running);
    assert!(sm.can_go_back());
    assert!(sm.back());
    assert_eq!(sm.page, WizardPage::Options);

    // 2. Existing installation switches mode to ExistingInstall (Update / Repair / Uninstall).
    fs::create_dir_all(valid_dir.join(MODS_SUBDIR)).unwrap();
    fs::write(valid_dir.join(MODS_SUBDIR).join(ASI_FILENAME), b"MZ").unwrap();
    fs::write(valid_dir.join(VERSION_FILENAME), "2.0.0\n").unwrap();

    let mut sm2 = WizardState::new(Some(valid_dir.clone()), vec![]);
    assert!(matches!(
        sm2.mode,
        WizardMode::ExistingInstall {
            installed_version: Some(ref v),
            ..
        } if v == "2.0.0"
    ));
    assert_eq!(sm2.action, WizardAction::Update);
    sm2.select_action(WizardAction::Uninstall);
    assert!(sm2.action.is_uninstall());
    sm2.finish(WizardOutcome::Installed {
        version: "2.0.0".to_owned(),
        blake3_short: "abcdef0123456789".to_owned(),
        already_up_to_date: false,
        shortcuts_created: 3,
    });
    assert_eq!(sm2.page, WizardPage::Complete);
    assert!(!sm2.can_go_back());
    sm2.return_to_manage();
    assert_eq!(sm2.page, WizardPage::Welcome);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn update_brings_back_a_missing_start_menu_entry_but_not_a_deleted_desktop_shortcut() {
    use americasm_installer::{
        InstallOptions, START_MENU_SUBDIR, build_shortcut_specs, refresh_keeps_shortcut,
    };

    let root = fresh_temp_dir("refresh_shortcuts");
    let target = root.join("Larp Game");
    let desktop = root.join("Desktop");
    let programs = root.join("Programs");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&desktop).unwrap();
    let specs = build_shortcut_specs(
        &target,
        &InstallOptions::default(),
        Some(&desktop),
        Some(&programs),
    );
    let (desk, start) = (&specs[0], &specs[1]);

    // Both missing (the 1.2.0 report: Windows Search finds nothing after the update).
    assert!(!refresh_keeps_shortcut(desk, &target, Some(&programs)));
    assert!(refresh_keeps_shortcut(start, &target, Some(&programs)));

    // A Start menu entry of another install at that path is left alone.
    fs::create_dir_all(programs.join(START_MENU_SUBDIR)).unwrap();
    let other: Vec<u8> = r"D:\Other Game\AmericasM.exe"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(&start.link_path, &other).unwrap();
    assert!(!refresh_keeps_shortcut(start, &target, Some(&programs)));

    // This folder's own shortcuts are refreshed.
    let own: Vec<u8> = target
        .join("AmericasM.exe")
        .to_string_lossy()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(&start.link_path, &own).unwrap();
    fs::write(&desk.link_path, &own).unwrap();
    assert!(refresh_keeps_shortcut(start, &target, Some(&programs)));
    assert!(refresh_keeps_shortcut(desk, &target, Some(&programs)));

    // No known Start menu folder: nothing is added.
    fs::remove_file(&start.link_path).unwrap();
    assert!(!refresh_keeps_shortcut(start, &target, None));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn shortcut_formatting_and_silent_launcher_spec_enforce_larp_mp_zero_and_isolation() {
    use americasm_installer::{
        InstallOptions, LauncherConfig, PLAY_SHORTCUT_FILENAME, START_MENU_SUBDIR,
        build_game_launch_spec, build_shortcut_specs, format_launch_shortcut_args,
        prepare_isolated_launch_dirs, read_launcher_config, write_launcher_config,
        write_launcher_script,
    };

    // 1. Shortcut argument quoting strips trailing slash so CommandLineToArgvW never breaks!
    assert_eq!(
        format_launch_shortcut_args(Path::new(r"K:\Larp Game\")),
        r#"--launch --target "K:\Larp Game""#
    );
    assert_eq!(
        format_launch_shortcut_args(Path::new(r"C:\Program Files\AmericasM")),
        r#"--launch --target "C:\Program Files\AmericasM""#
    );

    let target = PathBuf::from(r"K:\Larp Game");
    let desktop = PathBuf::from(r"C:\Users\Player\Desktop");
    let programs =
        PathBuf::from(r"C:\Users\Player\AppData\Roaming\Microsoft\Windows\Start Menu\Programs");
    let specs = build_shortcut_specs(
        &target,
        &InstallOptions::default(),
        Some(&desktop),
        Some(&programs),
    );
    // Desktop and Start menu only: the program itself sits in the game folder.
    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].link_path, desktop.join(PLAY_SHORTCUT_FILENAME));
    assert_eq!(
        specs[1].link_path,
        programs
            .join(START_MENU_SUBDIR)
            .join(PLAY_SHORTCUT_FILENAME)
    );
    for s in &specs {
        let program = target.join(americasm_installer::PROGRAM_EXE_FILENAME);
        assert_eq!(s.target_exe, program);
        assert_eq!(s.icon_path, program);
        assert_eq!(s.arguments, r#"--hub --target "K:\Larp Game""#);
    }

    // Disabling Desktop + Start Menu makes no shortcut.
    let opts_min = InstallOptions {
        create_desktop_shortcut: false,
        create_start_menu_shortcut: false,
        auto_update_on_launch: false,
        purge_data_mp_on_uninstall: false,
    };
    let min_specs = build_shortcut_specs(&target, &opts_min, Some(&desktop), Some(&programs));
    assert!(min_specs.is_empty());

    // 2. Game launch spec enforces LARP_MP=0, AMERICASM_MP=1, CTA_MP=1, data-mp isolation!
    let root = fresh_temp_dir("launch_spec");
    let runtime = root.join("runtime");
    let game_dir = root.join("game");
    fs::create_dir_all(runtime.join("bin")).unwrap();
    fs::create_dir_all(&game_dir).unwrap();
    let sp_hash_before = seed_sp_data_dir(&runtime);
    fs::write(runtime.join("bin").join("larp.exe"), b"MZ").unwrap();
    fs::write(game_dir.join("game_scarlett_master.exe"), b"MZ").unwrap();
    fs::write(
        runtime.join("game-dir.txt"),
        format!("{}\n", game_dir.display()),
    )
    .unwrap();
    fs::write(
        runtime.join("options.ini"),
        "frame_rate = 60\nstream_budget = 8192\n",
    )
    .unwrap();

    let spec = build_game_launch_spec(&runtime).expect("build game launch spec");
    assert_eq!(spec.larp_exe, runtime.join("bin").join("larp.exe"));
    assert_eq!(
        spec.args,
        vec![
            "run".to_owned(),
            game_dir
                .join("game_scarlett_master.exe")
                .to_string_lossy()
                .into_owned(),
            "--execute".to_owned(),
            "--stream-budget".to_owned(),
            "8192".to_owned(),
            "--".to_owned(),
            "-skipToIIS".to_owned(),
        ]
    );
    assert_eq!(
        spec.env.get("LARP_MP").map(String::as_str),
        Some("0"),
        "standalone americasm.asi MUST set LARP_MP=0"
    );
    assert_eq!(spec.env.get("AMERICASM_MP").map(String::as_str), Some("1"));
    assert_eq!(spec.env.get("CTA_MP").map(String::as_str), Some("1"));
    assert_eq!(
        spec.env.get("LARP_DATA_DIR").map(String::as_str),
        Some(runtime.join(DATA_MP_SUBDIR).to_string_lossy().as_ref())
    );
    assert_eq!(
        spec.env.get("AMERICASM_DATA_DIR").map(String::as_str),
        Some(runtime.join(DATA_MP_SUBDIR).to_string_lossy().as_ref())
    );

    // Launcher preferences persist strictly inside data-mp/config/launcher.ini!
    assert!(
        read_launcher_config(&runtime)
            .unwrap()
            .auto_update_on_launch
    );
    write_launcher_config(
        &runtime,
        &LauncherConfig {
            auto_update_on_launch: false,
            series_s_mode: false,
        },
    )
    .unwrap();
    assert!(
        !read_launcher_config(&runtime)
            .unwrap()
            .auto_update_on_launch
    );

    // Play-AmericasM.cmd and bin/launch-americasm.ps1 set LARP_MP=0 and delegate to --launch!
    let cmd_path = write_launcher_script(&runtime).unwrap();
    let cmd_text = fs::read_to_string(&cmd_path).unwrap();
    assert!(cmd_text.contains("set LARP_MP=0"));
    assert!(!cmd_text.contains("LARP_MP=1"));
    assert!(cmd_text.contains("--launch --target"));
    let ps1_text = fs::read_to_string(runtime.join("bin").join("launch-americasm.ps1")).unwrap();
    assert!(ps1_text.contains("$env:LARP_MP = '0'"));
    assert!(!ps1_text.contains("$env:LARP_MP = '1'"));

    prepare_isolated_launch_dirs(&runtime).unwrap();
    let sp_hash_after = hash_directory_tree_blake3(&runtime.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn zero_save_seeding_isolation_v2_save_free_native_boot() {
    let root = fresh_temp_dir("zero_save_v2");
    let staging = root.join("release");
    let target = root.join("runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let sp_hash_before = seed_sp_data_dir(&target);

    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let payload = b"MZ\x90\x00V2-SAVE-FREE-NATIVE-BOOT-MODULE";
    let asi_src = staging.join(ASI_FILENAME);
    let sig_src = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&asi_src, payload).unwrap();
    sign_asi_bytes(payload, ASI_FILENAME, "2.0.0", &signer)
        .unwrap()
        .save_json(&sig_src)
        .unwrap();
    write_signed_profile(&staging, &signer, "2.0.0");

    install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: asi_src,
        sig_path: sig_src,
        expected_pubkey_hex: pubkey_hex,
        expected_version: Some("2.0.0".to_owned()),
    })
    .expect("v2 install must succeed");

    // V2 Save-Free Native Boot: ZERO embedded save files seeded into data-mp/!
    assert!(
        !target.join(DATA_MP_SUBDIR).join("7952987A").exists(),
        "V2 installer must NOT seed any embedded freeroam save files into data-mp/"
    );
    let sp_hash_after = hash_directory_tree_blake3(&target.join(SP_DATA_SUBDIR)).unwrap();
    assert_eq!(sp_hash_before, sp_hash_after);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn direct_connect_sanitizer_does_not_panic_on_non_ascii_at_prefix_boundary() {
    // Byte 12 falls inside the multi-byte char: slicing at a fixed index used to panic.
    for input in [
        "abcdefghijk\u{e9}",
        "play.example.\u{e9}",
        "abcdefghij\u{1F600}x",
        "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}",
    ] {
        assert!(
            americasm_installer::sanitize_direct_connect_addr(input).is_err(),
            "{input:?}"
        );
    }
}

#[test]
fn sp_guard_rejects_unc_form_of_sp_data_child_data_mp() {
    let base = fresh_temp_dir("unc_sp");
    let game = base.join("Larp Game");
    let nested = game.join("data").join("x");
    fs::create_dir_all(&nested).unwrap();
    fs::write(game.join("options.ini"), b"sp").unwrap();
    let local = nested.join("data-mp");
    // `C:\a\b` -> `\\localhost\C$\a\b` (administrative share of the same volume).
    let s = local.to_string_lossy().into_owned();
    let (drive, rest) = s.split_at(2);
    let unc = PathBuf::from(format!(r"\\localhost\{}${}", &drive[..1], rest));
    assert!(americasm_installer::guard_installer_safe_output_path(&local).is_err());
    if fs::metadata(unc.parent().unwrap()).is_ok() {
        assert!(
            americasm_installer::guard_installer_safe_output_path(&unc).is_err(),
            "UNC form must be rejected too: {}",
            unc.display()
        );
    } else {
        eprintln!("admin share not reachable; UNC half skipped");
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn validate_allowed_https_url_does_not_panic_on_non_ascii() {
    // 'e-acute' occupies bytes 7..9, so byte 8 is mid-character.
    for u in [
        "https:/\u{e9}.example/x",
        "a\u{e5}\u{e5}\u{e5}\u{e5}",
        "https://\u{e9}.example/x",
    ] {
        assert!(
            validate_allowed_https_url(u, &["github.com"]).is_err(),
            "{u}"
        );
    }
}

#[test]
fn install_uninstall_update_reject_game_install_and_sp_data_as_target_dir() {
    let root = fresh_temp_dir("sp_target_guard");
    let staging = root.join("release");
    fs::create_dir_all(&staging).unwrap();
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let asi_bytes = b"MZ\x90\x00AMERICASM-TARGET-GUARD";
    let asi_path = staging.join(ASI_FILENAME);
    let sig_path = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&asi_path, asi_bytes).unwrap();
    let sig = sign_asi_bytes(asi_bytes, ASI_FILENAME, "1.0.0", &signer).unwrap();
    sig.save_json(&sig_path).unwrap();

    // Original game install (contains game_scarlett_master.exe), a subfolder of it, a
    // `Leonardo\game` path, and SP `data\` itself (also with a Windows-trimmed trailing dot).
    let game = root.join("xbox_game");
    fs::create_dir_all(game.join("sub")).unwrap();
    fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    let leonardo = root.join("Leonardo").join("game");
    let sp_data = root.join("Larp Game").join(SP_DATA_SUBDIR);
    fs::create_dir_all(&leonardo).unwrap();
    fs::create_dir_all(&sp_data).unwrap();
    let sp_data_dot = root.join("Larp Game").join("data.");

    for target in [
        game.clone(),
        game.join("sub"),
        leonardo,
        sp_data,
        sp_data_dot,
    ] {
        let before = hash_directory_tree_blake3(&target).unwrap();
        let err = install_verified(&InstallRequest {
            target_dir: target.clone(),
            asi_path: asi_path.clone(),
            sig_path: sig_path.clone(),
            expected_pubkey_hex: pubkey_hex.clone(),
            expected_version: Some("1.0.0".to_owned()),
        })
        .expect_err("install into protected target must fail");
        assert!(
            matches!(err, InstallerError::UnsafePath(_)),
            "{target:?}: {err:?}"
        );
        assert!(matches!(
            uninstall(&target, true),
            Err(InstallerError::UnsafePath(_))
        ));
        assert!(matches!(
            americasm_installer::write_launcher_script(&target),
            Err(InstallerError::UnsafePath(_))
        ));
        let update = apply_verified_staged_update(
            &target,
            &StagedUpdatePayload {
                version: "1.0.0".to_owned(),
                asi_asset_name: ASI_FILENAME.to_owned(),
                asi_bytes: asi_bytes.to_vec(),
                asi_sig_json: sig.to_json(),
                signatures_toml: None,
                setup_exe: None,
                load_proxy: None,
            },
            &pubkey_hex,
        );
        assert!(
            matches!(update, Err(InstallerError::UnsafePath(_))),
            "{target:?}"
        );
        assert_eq!(
            hash_directory_tree_blake3(&target).unwrap(),
            before,
            "{target:?} must be untouched"
        );
        assert!(!target.join(MODS_SUBDIR).exists());
        assert!(!target.join(DATA_MP_SUBDIR).exists());
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn signed_update_refuses_downgrade_but_allows_same_version_repair() {
    let root = fresh_temp_dir("no_downgrade");
    let staging = root.join("release");
    let target = root.join("runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());

    let v11 = b"MZ\x90\x00AMERICASM-V1-1-0-CURRENT";
    let asi_src = staging.join(ASI_FILENAME);
    let sig_src = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&asi_src, v11).unwrap();
    sign_asi_bytes(v11, ASI_FILENAME, "1.1.0", &signer)
        .unwrap()
        .save_json(&sig_src)
        .unwrap();
    write_signed_profile(&staging, &signer, "1.1.0");
    install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: asi_src,
        sig_path: sig_src,
        expected_pubkey_hex: pubkey_hex.clone(),
        expected_version: Some("1.1.0".to_owned()),
    })
    .expect("install v1.1.0");

    // A validly signed but older build is refused and nothing changes.
    let v10 = b"MZ\x90\x00AMERICASM-V1-0-0-OLD";
    let err = apply_verified_staged_update(
        &target,
        &StagedUpdatePayload {
            version: "1.0.0".to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: v10.to_vec(),
            asi_sig_json: sign_asi_bytes(v10, ASI_FILENAME, "1.0.0", &signer)
                .unwrap()
                .to_json(),
            signatures_toml: None,
            setup_exe: None,
            load_proxy: None,
        },
        &pubkey_hex,
    )
    .expect_err("signed downgrade must be refused");
    assert!(matches!(err, InstallerError::Manifest(_)), "{err:?}");
    assert_eq!(
        fs::read(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
        v11
    );
    assert_eq!(read_installed_version(&target), "1.1.0");

    // Re-applying the same signed version (repair / --force) still works.
    let report = apply_verified_staged_update(
        &target,
        &StagedUpdatePayload {
            version: "1.1.0".to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: v11.to_vec(),
            asi_sig_json: sign_asi_bytes(v11, ASI_FILENAME, "1.1.0", &signer)
                .unwrap()
                .to_json(),
            signatures_toml: None,
            setup_exe: None,
            load_proxy: None,
        },
        &pubkey_hex,
    )
    .expect("same-version repair must succeed");
    assert_eq!(report.installed_version, "1.1.0");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn manifest_check_without_pinned_key_rejects_self_signed_manifest() {
    let dir = fresh_temp_dir("lib01_self_signed");
    let rogue = PlayerIdentity::generate().unwrap();
    let sig = sign_asi_bytes(b"ROGUE-RELEASE", ASI_FILENAME, "99.0.0", &rogue).unwrap();
    let manifest = dir.join("latest.json");
    fs::write(
        &manifest,
        format!(
            r#"{{"version":"{}","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}","download_url":"http://evil.invalid/americasm.asi"}}"#,
            sig.version, sig.filename, sig.blake3_hex, sig.signer_pubkey_hex, sig.signature_hex
        ),
    )
    .unwrap();

    // Self-consistent signature, but no pin: must not be reported as a verified update.
    let err = americasm_installer::check_update_from_local_file(&manifest, "1.0.0", None)
        .expect_err("self-signed manifest must be rejected without a pinned key");
    assert!(matches!(err, InstallerError::Manifest(_)), "{err:?}");

    // An explicit pin of that key is still honoured (operator opt-in).
    let pinned = encode_ed25519_pubkey_hex(&rogue.verifying_key_bytes());
    let res = americasm_installer::check_update_from_local_file(&manifest, "1.0.0", Some(&pinned))
        .expect("explicitly pinned key verifies");
    assert!(res.update_available);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn install_never_writes_an_mp_opt_in_marker_beside_the_asi() {
    let root = fresh_temp_dir("no_mods_marker");
    let staging = root.join("release");
    let target = root.join("runtime");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let asi = b"MZ\x90\x00AMERICASM-NO-MODS-MARKER";
    let asi_src = staging.join(ASI_FILENAME);
    let sig_src = staging.join(ASI_SIDECAR_FILENAME);
    fs::write(&asi_src, asi).unwrap();
    sign_asi_bytes(asi, ASI_FILENAME, "1.0.0", &signer)
        .unwrap()
        .save_json(&sig_src)
        .unwrap();
    write_signed_profile(&staging, &signer, "1.0.0");
    install_verified(&InstallRequest {
        target_dir: target.clone(),
        asi_path: asi_src,
        sig_path: sig_src,
        expected_pubkey_hex: pubkey_hex,
        expected_version: Some("1.0.0".to_owned()),
    })
    .expect("install");
    // The install marker lives in the target root, where the ASI does not look...
    assert!(target.join(ENABLED_MARKER_FILENAME).is_file());
    // ...and nothing beside the ASI may opt it into MP without AMERICASM_MP=1.
    for name in ["americasm-mp.enabled", "cta-mp.enabled"] {
        assert!(
            !target.join(MODS_SUBDIR).join(name).exists(),
            "{name} must never be written beside the ASI"
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[cfg(windows)]
#[test]
fn hub_write_guards_fail_closed_on_dangling_junction() {
    let base = fresh_temp_dir("hub_dangling_junction");
    let dest = base.join("gone");
    let link = base.join(DATA_MP_SUBDIR);
    fs::create_dir_all(&dest).unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&dest)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !made {
        eprintln!("mklink /J unavailable; dangling-junction test skipped");
        let _ = fs::remove_dir_all(&base);
        return;
    }
    fs::remove_dir(&dest).unwrap();
    assert!(link.symlink_metadata().is_ok() && fs::canonicalize(&link).is_err());
    assert!(matches!(
        americasm_installer::guard_installer_mp_write_path(&link.join("known_servers.json")),
        Err(InstallerError::UnsafePath(_))
    ));
    assert!(matches!(
        americasm_installer::guard_installer_safe_output_path(&link),
        Err(InstallerError::UnsafePath(_))
    ));
    let _ = fs::remove_dir(&link);
    let _ = fs::remove_dir_all(&base);
}

/// The upscaler folders (`<PREFIX>_DLSS_PATH`, `<PREFIX>_FSR_PATH`) follow the folder of the host
/// program (`bin\` for larp, the folder root for VODKA).
#[test]
fn upscaler_paths_follow_the_host_program_folder() {
    use americasm_installer::wizard::build_game_launch_spec;

    let base = std::env::temp_dir().join(format!("americasm-upscaler-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let game = base.join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    let make = |name: &str, exe_rel: &str| {
        let root = base.join(name);
        let exe = root.join(exe_rel);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"MZ").unwrap();
        std::fs::create_dir_all(root.join("mods")).unwrap();
        std::fs::write(root.join("game-dir.txt"), game.to_string_lossy().as_bytes()).unwrap();
        root
    };
    let env_path = |spec: &americasm_installer::GameLaunchSpec, key: &str| {
        spec.env.get(key).map(std::path::PathBuf::from)
    };

    // larp keeps its program and the upscaler folders in `bin\`.
    let larp = make("larp", "bin/larp.exe");
    let spec = build_game_launch_spec(&larp).unwrap();
    assert_eq!(
        env_path(&spec, "LARP_DLSS_PATH"),
        Some(larp.join("bin").join("dlss"))
    );
    assert_eq!(
        env_path(&spec, "LARP_FSR_PATH"),
        Some(larp.join("bin").join("fsr"))
    );

    // VODKA's zip puts `vodka.exe`, `dlss\` and `fsr\` at the folder root: no `bin\`.
    let vodka = make("vodka", "vodka.exe");
    let spec = build_game_launch_spec(&vodka).unwrap();
    assert_eq!(spec.larp_exe, vodka.join("vodka.exe"));
    assert_eq!(env_path(&spec, "LARP_DLSS_PATH"), Some(vodka.join("dlss")));
    assert_eq!(env_path(&spec, "LARP_FSR_PATH"), Some(vodka.join("fsr")));

    // A host with its own prefix gets the folders under it and, as before, under the `LARP_`
    // names.
    let ocean = make("ocean", "victory.exe");
    let spec = build_game_launch_spec(&ocean).unwrap();
    for name in ["VICTORY_DLSS_PATH", "LARP_DLSS_PATH"] {
        assert_eq!(env_path(&spec, name), Some(ocean.join("dlss")), "{name}");
    }
    for name in ["VICTORY_FSR_PATH", "LARP_FSR_PATH"] {
        assert_eq!(env_path(&spec, name), Some(ocean.join("fsr")), "{name}");
    }

    let _ = std::fs::remove_dir_all(&base);
}

/// The controller options reach every host under its own prefix and, as before, under the
/// `LARP_` names; the larp-only left-click melee option stays as it was.
#[test]
fn controller_options_use_the_prefix_of_the_host() {
    use americasm_installer::wizard::build_game_launch_spec;

    let base = fresh_temp_dir("controller-prefix");
    let game = base.join("game");
    fs::create_dir_all(&game).unwrap();
    fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    let make = |name: &str, exe_rel: &str, hosts_file: Option<&str>| {
        let root = base.join(name);
        let exe = root.join(exe_rel);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"MZ").unwrap();
        fs::write(root.join("game-dir.txt"), game.to_string_lossy().as_bytes()).unwrap();
        if let Some(text) = hosts_file {
            fs::write(root.join("americasm-hosts.toml"), text).unwrap();
        }
        root
    };
    let value = |spec: &americasm_installer::GameLaunchSpec, key: &str| spec.env.get(key).cloned();

    for (name, exe, hosts_file, prefix) in [
        ("larp", "bin/larp.exe", None, "LARP"),
        ("vodka", "vodka.exe", None, "LARP"),
        ("ocean", "victory.exe", None, "VICTORY"),
        (
            "nova",
            "nova.exe",
            Some("[[host]]\nexe = \"nova.exe\"\nenv_prefix = \"NOVA\"\n"),
            "NOVA",
        ),
    ] {
        let spec = build_game_launch_spec(&make(name, exe, hosts_file)).unwrap();
        assert_eq!(spec.env_prefix, prefix, "{name}");
        // VODKA turns the trigger effects on by itself when a PlayStation pad is connected;
        // `1` would force them on Xbox pads too, so it gets no `DS_TRIGGERS` at all.
        let triggers = (name != "vodka").then_some("1");
        assert_eq!(
            value(&spec, &format!("{prefix}_DS_TRIGGERS")).as_deref(),
            triggers,
            "{name}"
        );
        assert_eq!(
            value(&spec, &format!("{prefix}_PROMPTS")).as_deref(),
            Some("auto")
        );
        // The `LARP_` names stay for every host, as they always were.
        assert_eq!(
            value(&spec, "LARP_DS_TRIGGERS").as_deref(),
            triggers,
            "{name}"
        );
        assert_eq!(value(&spec, "LARP_PROMPTS").as_deref(), Some("auto"));
        assert_eq!(
            value(&spec, "LARP_LMB_MELEE").as_deref(),
            Some("1"),
            "{name}"
        );
    }

    let _ = fs::remove_dir_all(&base);
}

/// A profile's `extra_env` is applied once, last, on every launch path, and only adds: it never
/// leaves a second spelling of a variable the launcher sets, and the names the launcher manages
/// are refused when the profile is read. VODKA's built-in `LARP_MOUSE_RAW_THREAD=0` reaches both
/// the portable and the AppData launch.
#[test]
fn extra_env_never_collides_with_what_the_launcher_sets() {
    use americasm_installer::AppDataLayout;
    use americasm_installer::wizard::{
        build_game_launch_spec, build_game_launch_spec_with_appdata,
    };

    let base = fresh_temp_dir("extra-env");
    let game = base.join("game");
    fs::create_dir_all(&game).unwrap();
    fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    let make = |name: &str, exe: &str, hosts_file: Option<&str>| {
        let root = base.join(name);
        fs::create_dir_all(root.join(exe).parent().unwrap()).unwrap();
        fs::write(root.join(exe), b"MZ").unwrap();
        fs::write(root.join("game-dir.txt"), game.to_string_lossy().as_bytes()).unwrap();
        if let Some(text) = hosts_file {
            fs::write(root.join("americasm-hosts.toml"), text).unwrap();
        }
        root
    };
    let count = |spec: &americasm_installer::GameLaunchSpec, name: &str| {
        spec.env
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(name))
            .count()
    };
    let layout = AppDataLayout::from_root(base.join("LocalAppData").join("AmericasM"));

    let nova = make(
        "nova",
        "nova.exe",
        Some(
            "[[host]]\nexe = \"nova.exe\"\nenv_prefix = \"NOVA\"\n\
             extra_env = [\"larp_data_dir=C:\\\\sp\", \"LARP_SERIES_S=1\", \"localappdata=C:\\\\x\", \
             \"NOVA_OPTION=1\"]\n",
        ),
    );
    for series_s in [false, true] {
        let portable = if series_s {
            build_game_launch_spec_with_appdata(&nova, None, true, None).unwrap()
        } else {
            build_game_launch_spec(&nova).unwrap()
        };
        let appdata =
            build_game_launch_spec_with_appdata(&nova, None, series_s, Some(&layout)).unwrap();
        for (mode, spec, data) in [
            ("portable", &portable, nova.join("data-mp")),
            ("appdata", &appdata, layout.data_mp_dir.clone()),
        ] {
            let what = format!("{mode}, series_s={series_s}");
            assert_eq!(count(spec, "LARP_DATA_DIR"), 1, "{what}");
            assert_eq!(
                spec.env.get("LARP_DATA_DIR").map(String::as_str),
                Some(data.to_string_lossy().as_ref()),
                "{what}"
            );
            assert_eq!(count(spec, "LOCALAPPDATA"), 0, "{what}");
            assert_eq!(
                spec.env.get("NOVA_OPTION").map(String::as_str),
                Some("1"),
                "{what}"
            );
            // `LARP_SERIES_S` comes from the Series S switch alone.
            assert_eq!(
                count(spec, "LARP_SERIES_S"),
                usize::from(series_s),
                "{what}"
            );
        }
    }

    // VODKA's built-in entry reaches the portable and the AppData launch.
    let vodka = make("vodka", "vodka.exe", None);
    let portable = build_game_launch_spec(&vodka).unwrap();
    let appdata = build_game_launch_spec_with_appdata(&vodka, None, false, Some(&layout)).unwrap();
    for (mode, spec) in [("portable", &portable), ("appdata", &appdata)] {
        assert_eq!(
            spec.env.get("LARP_MOUSE_RAW_THREAD").map(String::as_str),
            Some("0"),
            "{mode}"
        );
    }
    // larp has no extra variable.
    let larp = make("larp", "bin/larp.exe", None);
    assert_eq!(
        count(
            &build_game_launch_spec(&larp).unwrap(),
            "LARP_MOUSE_RAW_THREAD"
        ),
        0
    );

    let _ = fs::remove_dir_all(&base);
}

/// Crossplay across host runtimes: the mod is also placed where each host loads mods from, the
/// launch environment uses the variable names of the detected host, and a fork nobody listed is
/// handled by its profile file or by what its program contains.
#[test]
fn host_forks_get_the_mod_where_they_load_it_and_their_own_launch_env() {
    use americasm_installer::host::{ASI_AS_DLL_FILENAME, HostSource, detect_host_in};
    use americasm_installer::install_host_mod_copy_with;
    use americasm_installer::wizard::build_game_launch_spec;

    let base = std::env::temp_dir().join(format!("americasm-hostforks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let game = base.join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    let lad = base.join("localappdata");

    let make = |name: &str, exe_rel: &str, exe_bytes: &[u8]| {
        let root = base.join(name);
        let exe = root.join(exe_rel);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, exe_bytes).unwrap();
        std::fs::create_dir_all(root.join("mods")).unwrap();
        std::fs::write(
            root.join("mods").join("americasm-signatures.toml"),
            b"# sigs",
        )
        .unwrap();
        std::fs::write(root.join("game-dir.txt"), game.to_string_lossy().as_bytes()).unwrap();
        root
    };

    // larp family: the standard `<root>/mods` is already right, nothing extra is written.
    let larp = make("larp", "bin/larp.exe", b"MZ");
    assert_eq!(detect_host_in(&larp, Some(&lad)).unwrap().name, "larp");
    assert!(
        install_host_mod_copy_with(&larp, b"asi", Some(&lad))
            .unwrap()
            .is_empty()
    );
    let spec = build_game_launch_spec(&larp).unwrap();
    assert_eq!(spec.larp_exe, larp.join("bin").join("larp.exe"));
    assert!(spec.env.contains_key("LARP_DATA_DIR"));

    // VODKA: only `mods` beside vodka.exe is read.
    let vodka = make("vodka", "bin/vodka.exe", b"MZ");
    let copies = install_host_mod_copy_with(&vodka, b"asi", Some(&lad)).unwrap();
    assert_eq!(
        copies,
        [vodka.join("bin").join("mods").join("americasm.asi")]
    );
    assert_eq!(std::fs::read(&copies[0]).unwrap(), b"asi");
    assert!(
        copies[0]
            .with_file_name("americasm-signatures.toml")
            .is_file()
    );
    // Multiplayer is switched on by the launcher, never by a marker beside a copy.
    assert!(!copies[0].with_file_name("americasm-mp.enabled").exists());
    assert!(!copies[0].with_file_name("cta-mp.enabled").exists());

    // OceanDrive: `.dll` only, from the per-user folder, with `VICTORY_*` variables.
    let ocean = make("ocean", "victory.exe", b"MZ");
    let copies = install_host_mod_copy_with(&ocean, b"asi", Some(&lad)).unwrap();
    assert_eq!(
        copies,
        [lad.join("victory").join("mods").join(ASI_AS_DLL_FILENAME)]
    );
    let spec = build_game_launch_spec(&ocean).unwrap();
    assert_eq!(spec.larp_exe, ocean.join("victory.exe"));
    let data_mp = ocean.join("data-mp").to_string_lossy().into_owned();
    assert_eq!(spec.env.get("VICTORY_DATA_DIR"), Some(&data_mp));
    assert_eq!(spec.env.get("AMERICASM_DATA_DIR"), Some(&data_mp));
    assert_eq!(spec.args[0], "run");

    // A fork nobody listed, renamed program and renamed variables: recognised by content.
    let mut program = b"MZ...ini".to_vec();
    program.extend_from_slice(b"NOVA_DATA_DIRlogNOVA_CACHE_DIR");
    for i in 0..40 {
        program.extend_from_slice(format!("NOVA_OPTION_{i};").as_bytes());
    }
    program.extend_from_slice(b"NOVA_NO_MODS");
    let nova = make("nova", "bin/Supernova.exe", &program);
    std::fs::write(
        nova.join("bin").join("nova-launcher.exe"),
        b"NOVA_DATA_DIR NOVA_CACHE_DIR",
    )
    .unwrap();
    let host = detect_host_in(&nova, Some(&lad)).unwrap();
    assert_eq!(host.source, HostSource::Detected);
    assert_eq!(host.exe, nova.join("bin").join("Supernova.exe"));
    assert_eq!(host.env_prefix, "NOVA");
    let copies = install_host_mod_copy_with(&nova, b"asi", Some(&lad)).unwrap();
    assert_eq!(
        copies,
        [nova.join("bin").join("mods").join("americasm.asi")]
    );
    let spec = build_game_launch_spec(&nova).unwrap();
    assert_eq!(spec.larp_exe, nova.join("bin").join("Supernova.exe"));
    let data_mp = nova.join("data-mp").to_string_lossy().into_owned();
    assert_eq!(spec.env.get("NOVA_DATA_DIR"), Some(&data_mp));

    // A profile file wins over everything and needs no rebuild.
    let odd = make("odd", "runner.exe", b"MZ");
    std::fs::write(
        odd.join("americasm-hosts.toml"),
        "[[host]]\nname = \"oddfork\"\nexe = \"runner.exe\"\nenv_prefix = \"ODD\"\nmods_dir = '{root}\\plugins'\nmod_file = \"americasm.dll\"\n",
    )
    .unwrap();
    let host = detect_host_in(&odd, Some(&lad)).unwrap();
    assert_eq!(
        (host.name.as_str(), host.source),
        ("oddfork", HostSource::ProfileFile)
    );
    let copies = install_host_mod_copy_with(&odd, b"asi", Some(&lad)).unwrap();
    assert_eq!(copies, [odd.join("plugins").join("americasm.dll")]);
    let spec = build_game_launch_spec(&odd).unwrap();
    assert!(spec.env.contains_key("ODD_DATA_DIR"));
    assert_eq!(
        spec.env.get("AMERICASM_HOST").map(String::as_str),
        Some("oddfork")
    );

    // Nothing recognisable: no host, and the launch fails with a pointer to the profile file.
    let none = make("none", "tool.exe", b"MZ");
    assert!(detect_host_in(&none, Some(&lad)).is_none());
    assert!(build_game_launch_spec(&none).is_err());

    let _ = std::fs::remove_dir_all(&base);
}

/// The pass-through library is part of the normal install: signature checked with the release
/// key, placed only for a host that is not known to load the mod itself, removed on uninstall.
///
/// The full path needs a real host program (one that imports `xinput1_4.dll`) and the built
/// library, so that part runs only when `AMERICASM_TEST_HOST_EXE` and `AMERICASM_TEST_PROXY_DLL`
/// name them; the signature and "not needed" rules run everywhere.
#[test]
fn normal_install_places_the_signed_loader_for_hosts_without_a_mod_loader() {
    use americasm_installer::{
        PROXY_RELEASE_FILENAME, PROXY_RELEASE_SIG_FILENAME, install_signed_load_proxy,
    };

    let base = std::env::temp_dir().join(format!("americasm-autoproxy-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let release = base.join("release");
    fs::create_dir_all(&release).unwrap();
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey = signer.verifying_key_bytes();
    let other_key = PlayerIdentity::generate().unwrap().verifying_key_bytes();

    let real_proxy = std::env::var_os("AMERICASM_TEST_PROXY_DLL").map(PathBuf::from);
    let proxy_bytes = match &real_proxy {
        Some(path) => fs::read(path).unwrap(),
        None => b"MZ stand-in AMERICASM-LOAD-PROXY-V1".to_vec(),
    };
    fs::write(release.join(PROXY_RELEASE_FILENAME), &proxy_bytes).unwrap();
    sign_asi_bytes(&proxy_bytes, PROXY_RELEASE_FILENAME, "2.0.0", &signer)
        .unwrap()
        .save_json(&release.join(PROXY_RELEASE_SIG_FILENAME))
        .unwrap();

    // A host described as having no mod loader. The program is this test binary, or the real
    // host when one is given.
    let host_src = std::env::var_os("AMERICASM_TEST_HOST_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().unwrap());
    let target = base.join("host");
    fs::create_dir_all(target.join("mods")).unwrap();
    fs::copy(&host_src, target.join("runner.exe")).unwrap();
    fs::write(
        target.join("americasm-hosts.toml"),
        "[[host]]
exe = \"runner.exe\"
load = \"proxy\"
",
    )
    .unwrap();

    // A library signed by another key is refused before anything is written.
    assert!(install_signed_load_proxy(&target, &release, &other_key).is_err());
    assert!(!target.join("xinput1_4.dll").exists());

    if real_proxy.is_some() && std::env::var_os("AMERICASM_TEST_HOST_EXE").is_some() {
        let placed = install_signed_load_proxy(&target, &release, &pubkey)
            .unwrap()
            .expect("a host that imports xinput1_4.dll gets the loader");
        assert_eq!(placed, target.join("xinput1_4.dll"));
        assert_eq!(fs::read(&placed).unwrap(), proxy_bytes);
        assert_eq!(
            americasm_installer::remove_load_proxy(&target).unwrap(),
            std::slice::from_ref(&placed)
        );
        assert!(!placed.exists());
    } else {
        // R26: the test binary imports nothing the library can stand in for, so this host has
        // no way to load the mod: refused, and nothing is placed.
        assert!(install_signed_load_proxy(&target, &release, &pubkey).is_err());
        assert!(!target.join("xinput1_4.dll").exists());
        assert!(!target.join("version.dll").exists());
    }

    // A host that loads mods itself never gets the loader.
    let larp = base.join("larp");
    fs::create_dir_all(larp.join("bin")).unwrap();
    fs::copy(&host_src, larp.join("bin").join("larp.exe")).unwrap();
    assert_eq!(
        install_signed_load_proxy(&larp, &release, &pubkey).unwrap(),
        None
    );

    let _ = fs::remove_dir_all(&base);
}

/// The Series S switch reaches the host as `--console series-s` (larp reads no variable for
/// it), Series X is passed when it is off, and a host build without the flag gets neither.
#[test]
fn series_s_switch_reaches_the_host_command_line() {
    use americasm_installer::wizard::{
        build_game_launch_spec, build_game_launch_spec_with_appdata,
    };
    use americasm_installer::write_launcher_script;

    let base = fresh_temp_dir("console-flag");
    let game = base.join("game");
    fs::create_dir_all(&game).unwrap();
    fs::write(game.join("game_scarlett_master.exe"), b"MZ").unwrap();
    let make = |name: &str, exe_bytes: &[u8]| {
        let root = base.join(name);
        let exe = root.join("bin").join("larp.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, exe_bytes).unwrap();
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("game-dir.txt"), game.to_string_lossy().as_bytes()).unwrap();
        root
    };

    // larp's help text names both values; the flag sits right after `--execute`.
    let larp = make(
        "larp",
        b"MZ...no --console (the settings menu's choice, else Series X)--console series-x--console series-s...",
    );
    let default = build_game_launch_spec(&larp).unwrap();
    assert_eq!(&default.args[2..5], ["--execute", "--console", "series-x"]);
    let series_s = build_game_launch_spec_with_appdata(&larp, None, true, None).unwrap();
    assert_eq!(&series_s.args[2..5], ["--execute", "--console", "series-s"]);
    assert_eq!(
        series_s.args.iter().filter(|a| *a == "--console").count(),
        1
    );
    assert_eq!(series_s.args.last().map(String::as_str), Some("-skipToIIS"));
    let series_x = build_game_launch_spec_with_appdata(&larp, None, false, None).unwrap();
    assert_eq!(&series_x.args[3..5], ["--console", "series-x"]);

    // A build that does not know the flag is not handed one.
    let old = make("old", b"MZ");
    let spec = build_game_launch_spec_with_appdata(&old, None, true, None).unwrap();
    assert!(!spec.args.iter().any(|a| a == "--console"));

    // The fallback PowerShell launcher makes the same choice from the host program.
    write_launcher_script(&larp).unwrap();
    let ps1 = fs::read_to_string(larp.join("bin").join("launch-americasm.ps1")).unwrap();
    assert!(ps1.contains("Contains('--console series-s')"));
    assert!(ps1.contains("if ($SeriesS) { 'series-s' } else { 'series-x' }"));

    let _ = fs::remove_dir_all(&base);
}

/// `CTA_MP_HOST_UI_ACTIVE` tells AmericasM to switch every hook off (it is meant for a larp build
/// with its own multiplayer). None of AmericasM's own launches may pass an inherited one on.
#[test]
fn own_launchers_never_pass_on_the_host_ui_flag() {
    use americasm_installer::wizard::{HOST_UI_ACTIVE_ENV, is_inherited_env_to_strip};
    use americasm_installer::write_launcher_script;

    assert_eq!(HOST_UI_ACTIVE_ENV, "CTA_MP_HOST_UI_ACTIVE");
    for name in [
        "CTA_MP_HOST_UI_ACTIVE",
        "cta_mp_host_ui_active",
        "LARP_MP",
        "larp_data_dir",
    ] {
        assert!(
            is_inherited_env_to_strip(name, "LARP"),
            "{name} must be dropped"
        );
    }
    for name in [
        "AMERICASM_MP",
        "CTA_MP",
        "PATH",
        "CTA_MP_HOST_UI",
        "XLARP_MP",
    ] {
        assert!(
            !is_inherited_env_to_strip(name, "LARP"),
            "{name} must be kept"
        );
    }
    // A host with its own prefix loses its own settings too, and only its own.
    for name in ["VICTORY_DATA_DIR", "victory_dlss_path", "LARP_MP"] {
        assert!(
            is_inherited_env_to_strip(name, "VICTORY"),
            "{name} must be dropped"
        );
    }
    for name in ["VICTORY_DATA_DIR", "XVICTORY_MP", "VICTORYX"] {
        assert!(
            !is_inherited_env_to_strip(name, "LARP"),
            "{name} must be kept for another host"
        );
    }
    assert!(!is_inherited_env_to_strip("PATH", ""));

    let root = fresh_temp_dir("host-ui-flag");
    fs::create_dir_all(root.join("bin")).unwrap();
    let cmd = fs::read_to_string(write_launcher_script(&root).unwrap()).unwrap();
    assert!(cmd.contains("set \"CTA_MP_HOST_UI_ACTIVE=\""));
    let ps1 = fs::read_to_string(root.join("bin").join("launch-americasm.ps1")).unwrap();
    assert!(ps1.contains("Remove-Item env:CTA_MP_HOST_UI_ACTIVE -ErrorAction SilentlyContinue"));
    assert!(!ps1.contains("$env:CTA_MP_HOST_UI_ACTIVE ="));
    let _ = fs::remove_dir_all(&root);
}

/// R28: SemVer precedence. Numeric prerelease identifiers compare as numbers, build metadata
/// is ignored, and update selection agrees with the downgrade check.
#[test]
fn semver_precedence_follows_the_spec() {
    use std::cmp::Ordering::{Equal, Greater, Less};
    assert_eq!(compare_semver("1.0.0-rc.10", "1.0.0-rc.2"), Greater);
    assert_eq!(compare_semver("1.0.0-rc.2", "1.0.0-rc.10"), Less);
    assert_eq!(compare_semver("1.0.1+build.5", "1.0.1"), Equal);
    assert_eq!(compare_semver("1.0.1+5", "1.0.0"), Greater);
    assert_eq!(compare_semver("v1.0.1+20261211", "1.0.2"), Less);
    // SemVer 2.0 section 11 example chain.
    let chain = [
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
    ];
    for w in chain.windows(2) {
        assert_eq!(compare_semver(w[0], w[1]), Less, "{} < {}", w[0], w[1]);
        assert_eq!(compare_semver(w[1], w[0]), Greater, "{} > {}", w[1], w[0]);
    }
    assert_eq!(compare_semver("1.0.0-rc.01", "1.0.0-rc.1"), Equal);
    assert_eq!(
        compare_semver("1.0.0-rc.99999999999999999999999", "1.0.0-rc.2"),
        Greater
    );
}

/// R29: uninstall removes only files it can show are ours, keeps changed ones, and when a file
/// of ours cannot be removed it says so and keeps the record of installed files.
#[test]
fn uninstall_keeps_changed_files_and_reports_what_it_could_not_remove() {
    let root = fresh_temp_dir("r29_uninstall");
    let staging = root.join("release");
    let target = root.join("game");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&target).unwrap();
    let signer = PlayerIdentity::generate().unwrap();
    let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    let asi = b"MZ\x90\x00R29-MODULE";
    fs::write(staging.join(ASI_FILENAME), asi).unwrap();
    sign_asi_bytes(asi, ASI_FILENAME, "1.0.0", &signer)
        .unwrap()
        .save_json(&staging.join(ASI_SIDECAR_FILENAME))
        .unwrap();
    write_signed_profile(&staging, &signer, "1.0.0");
    let req = InstallRequest {
        target_dir: target.clone(),
        asi_path: staging.join(ASI_FILENAME),
        sig_path: staging.join(ASI_SIDECAR_FILENAME),
        expected_pubkey_hex: pubkey_hex,
        expected_version: None,
    };
    install_verified(&req).unwrap();
    americasm_installer::update_install_record(&target).unwrap();

    // The player edited the profile and wrote their own launcher under our old script name.
    let mods_profile = target.join(MODS_SUBDIR).join(SIGNATURES_TOML_FILENAME);
    fs::write(&mods_profile, b"[signatures]\n# my own tweaks\n").unwrap();
    let own_cmd = target.join("Play-AmericasM.cmd");
    fs::write(&own_cmd, b"@echo off\r\nstart mygame.exe\r\n").unwrap();

    let report = uninstall(&target, false).unwrap();
    assert!(report.removed_asi);
    assert!(!target.join(MODS_SUBDIR).join(ASI_FILENAME).exists());
    assert!(mods_profile.exists(), "a changed profile is kept");
    assert!(report.kept_modified.contains(&mods_profile));
    assert!(own_cmd.exists(), "a launcher that is not ours is kept");
    assert!(report.failed.is_empty(), "{:?}", report.failed);

    // A file of ours that is in use: reported, and the record stays for the next uninstall.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        install_verified(&req).unwrap();
        americasm_installer::update_install_record(&target).unwrap();
        let asi_path = target.join(MODS_SUBDIR).join(ASI_FILENAME);
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&asi_path)
            .unwrap();
        let report = uninstall(&target, true).unwrap();
        assert!(report.failed.contains(&asi_path), "{:?}", report.failed);
        assert!(!report.removed_data_mp);
        let record = target
            .join(DATA_MP_SUBDIR)
            .join(americasm_installer::INSTALL_RECORD_FILENAME);
        assert!(record.exists(), "the record is kept");
        drop(held);
        let report = uninstall(&target, true).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(!asi_path.exists());
        assert!(!target.join(DATA_MP_SUBDIR).exists());
    }
    let _ = fs::remove_dir_all(&root);
}
