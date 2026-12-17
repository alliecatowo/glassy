//! End-to-end tests exercising the ACTUAL `scripts/install.sh` in an isolated
//! temporary `HOME` against local `file://` release fixtures.
//!
//! Avoids duplicating installer logic in tests: every assertion runs
//! `bash scripts/install.sh` directly with `GLASSY_DOWNLOAD_BASE_URL=file://...`,
//! never touches the network, never modifies real `$HOME` or `/usr/local/bin`,
//! and cleans up all temporary files on drop.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SEQ: AtomicUsize = AtomicUsize::new(1);

struct InstallerSandbox {
    root: PathBuf,
    home: PathBuf,
    fixture: PathBuf,
}

impl InstallerSandbox {
    fn new(tag: &str) -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "glassy-inst-e2e-{tag}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        let home = root.join("home");
        let fixture = root.join("release-fixture");
        std::fs::create_dir_all(&home).expect("create temp HOME");
        std::fs::create_dir_all(&fixture).expect("create fixture dir");
        Self {
            root,
            home,
            fixture,
        }
    }

    fn host_asset_name() -> String {
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        let target = match (os, arch) {
            ("macos", "aarch64") => "aarch64-macos",
            ("macos", "x86_64") => "x86_64-macos",
            ("linux", "x86_64") => "x86_64-linux",
            ("linux", "aarch64") => "aarch64-linux",
            _ => panic!("unsupported host platform for installer test: {os}/{arch}"),
        };
        format!("glassy-{target}")
    }

    /// Write a tiny synthetic executable stub as the release asset and return its
    /// lowercase SHA-256 hex digest computed by the host's real hash tool.
    fn write_asset(&self, label: &str) -> (String, String) {
        let asset = Self::host_asset_name();
        let path = self.fixture.join(&asset);
        let body = format!("#!/bin/sh\nprintf '%s\\n' '{label}'\n");
        std::fs::write(&path, body).expect("write fixture asset");
        let sha = sha256_file(&path);
        (asset, sha)
    }

    fn write_sums(&self, content: &str) {
        std::fs::write(self.fixture.join("SHA256SUMS"), content).expect("write SHA256SUMS");
    }

    fn remove_sums(&self) {
        let _ = std::fs::remove_file(self.fixture.join("SHA256SUMS"));
    }

    fn run_installer(&self, extra_env: &[(&str, &str)], path_override: Option<&str>) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/install.sh");
        let base_url = format!("file://{}/", self.fixture.display());
        let mut cmd = Command::new("bash");
        cmd.arg(&script);
        cmd.env("HOME", &self.home);
        cmd.env("GLASSY_TAG", "v0.6.2-fixture");
        cmd.env("GLASSY_DOWNLOAD_BASE_URL", &base_url);
        cmd.env_remove("INSTALL_DIR");
        cmd.env_remove("NO_MODIFY_PATH");
        cmd.env_remove("GLASSY_INSECURE");
        if let Some(p) = path_override {
            cmd.env("PATH", p);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute scripts/install.sh")
    }
}

impl Drop for InstallerSandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn sha256_file(path: &Path) -> String {
    let out = if Command::new("sha256sum").arg("--version").output().is_ok() {
        Command::new("sha256sum")
            .arg(path)
            .output()
            .expect("run sha256sum")
    } else {
        Command::new("shasum")
            .args(["-a", "256"])
            .arg(path)
            .output()
            .expect("run shasum -a 256")
    };
    assert!(out.status.success(), "sha256 tool failed");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("hash token")
        .to_ascii_lowercase()
}

fn run_stub(bin: &Path) -> String {
    let out = Command::new(bin).output().expect("run installed stub");
    assert!(out.status.success(), "installed stub exited non-zero");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn installer_clean_install_in_isolated_temp_home_and_path_hint() {
    let sb = InstallerSandbox::new("clean");
    let (asset, sha) = sb.write_asset("glassy-fixture v1");
    sb.write_sums(&format!("{sha}  {asset}\n"));

    // Restrict PATH to standard system dirs so $HOME/.local/bin is NOT on PATH.
    let out = sb.run_installer(&[], Some("/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "clean install failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("checksum verified"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("is not on your PATH"),
        "expected PATH hint when ~/.local/bin is not on PATH:\n{stdout}"
    );

    let installed = sb.home.join(".local/bin/glassy");
    assert!(
        installed.is_file(),
        "binary missing at {}",
        installed.display()
    );
    let mode = std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "installed binary should be mode 0755");
    assert_eq!(run_stub(&installed), "glassy-fixture v1");

    // Ensure no leftover staging temp files remain beside the installed binary.
    let entries: Vec<String> = std::fs::read_dir(installed.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["glassy".to_string()]);
}

#[test]
fn installer_custom_dir_with_spaces_star_prefix_crlf_and_path_suppression() {
    let sb = InstallerSandbox::new("custom-dir");
    let (asset, sha) = sb.write_asset("glassy-fixture custom");
    // Exercise uppercase hex + GNU binary-mode `*` prefix + CRLF line endings.
    sb.write_sums(&format!("{} *{asset}\r\n", sha.to_ascii_uppercase()));

    let custom_dir = sb.root.join("my tools/bin");
    let custom_dir_str = custom_dir.display().to_string();
    let path_with_custom =
        format!("{custom_dir_str}:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin");

    let out = sb.run_installer(&[("INSTALL_DIR", &custom_dir_str)], Some(&path_with_custom));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "custom dir install failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("is not on your PATH"),
        "must not print PATH hint when INSTALL_DIR is already on PATH:\n{stdout}"
    );
    assert_eq!(
        run_stub(&custom_dir.join("glassy")),
        "glassy-fixture custom"
    );

    // Verify NO_MODIFY_PATH=1 suppresses hint even when INSTALL_DIR is not on PATH.
    let quiet_dir = sb.root.join("quiet-bin");
    let quiet_dir_str = quiet_dir.display().to_string();
    let out2 = sb.run_installer(
        &[("INSTALL_DIR", &quiet_dir_str), ("NO_MODIFY_PATH", "1")],
        Some("/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin"),
    );
    assert!(out2.status.success());
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(!stdout2.contains("is not on your PATH"));
}

#[test]
fn installer_refuses_checksum_mismatch_even_with_insecure_and_preserves_prior_binary() {
    let sb = InstallerSandbox::new("mismatch");
    let install_dir = sb.root.join("bin");
    let install_dir_str = install_dir.display().to_string();

    // First install v1 cleanly.
    let (asset, sha_v1) = sb.write_asset("glassy-fixture v1");
    sb.write_sums(&format!("{sha_v1}  {asset}\n"));
    let ok = sb.run_installer(&[("INSTALL_DIR", &install_dir_str)], None);
    assert!(ok.status.success());
    assert_eq!(run_stub(&install_dir.join("glassy")), "glassy-fixture v1");

    // Now replace asset with v2 but keep a wrong hash in SHA256SUMS.
    let (_asset, _sha_v2) = sb.write_asset("glassy-fixture v2-corrupt");
    sb.write_sums(&format!("{}\t{asset}\n", "0".repeat(64)));

    // Refuses normally AND refuses even with GLASSY_INSECURE=1.
    for extra in [
        vec![("INSTALL_DIR", install_dir_str.as_str())],
        vec![
            ("INSTALL_DIR", install_dir_str.as_str()),
            ("GLASSY_INSECURE", "1"),
        ],
    ] {
        let bad = sb.run_installer(&extra, None);
        let stderr = String::from_utf8_lossy(&bad.stderr);
        assert!(
            !bad.status.success(),
            "checksum mismatch must always abort (extra={extra:?})"
        );
        assert!(
            stderr.contains("checksum mismatch"),
            "expected checksum mismatch diagnostic, got:\n{stderr}"
        );
        // Existing v1 binary must remain completely intact.
        assert_eq!(run_stub(&install_dir.join("glassy")), "glassy-fixture v1");
    }
}

#[test]
fn installer_refuses_missing_entry_and_missing_sums_unless_insecure() {
    let sb = InstallerSandbox::new("missing-sums");
    let install_dir = sb.root.join("bin");
    let install_dir_str = install_dir.display().to_string();
    let (asset, _sha) = sb.write_asset("glassy-fixture unverified");

    // 1) SHA256SUMS present, but entry for this host target is absent (regression
    //    test for the `set -euo pipefail` silent grep abort bug).
    sb.write_sums(&format!("{}  glassy-other-platform\n", "a".repeat(64)));
    let miss_entry = sb.run_installer(&[("INSTALL_DIR", &install_dir_str)], None);
    let stderr = String::from_utf8_lossy(&miss_entry.stderr);
    assert!(!miss_entry.status.success());
    assert!(
        stderr.contains(&format!("{asset} not found in SHA256SUMS"))
            && stderr.contains("Refusing to install an unverified binary"),
        "expected clean fail-closed missing-entry error, got:\n{stderr}"
    );
    assert!(!install_dir.join("glassy").exists());

    // 1b) Explicit GLASSY_INSECURE=1 opt-in allows install when entry is absent.
    let insecure_entry = sb.run_installer(
        &[("INSTALL_DIR", &install_dir_str), ("GLASSY_INSECURE", "1")],
        None,
    );
    let stderr1b = String::from_utf8_lossy(&insecure_entry.stderr);
    assert!(
        insecure_entry.status.success(),
        "GLASSY_INSECURE=1 should allow missing SHA256SUMS entry:\n{stderr1b}"
    );
    assert!(stderr1b.contains("warn:"), "expected warning:\n{stderr1b}");
    std::fs::remove_file(install_dir.join("glassy")).expect("clean up before missing-file test");

    // 2) SHA256SUMS completely missing -> fails closed by default.
    sb.remove_sums();
    let miss_file = sb.run_installer(&[("INSTALL_DIR", &install_dir_str)], None);
    let stderr2 = String::from_utf8_lossy(&miss_file.stderr);
    assert!(!miss_file.status.success());
    assert!(
        stderr2.contains("SHA256SUMS not available")
            && stderr2.contains("Refusing to install an unverified binary"),
        "expected clean missing-SHA256SUMS error, got:\n{stderr2}"
    );
    assert!(!install_dir.join("glassy").exists());

    // 3) Explicit GLASSY_INSECURE=1 opt-in allows install when SHA256SUMS is absent.
    let insecure = sb.run_installer(
        &[("INSTALL_DIR", &install_dir_str), ("GLASSY_INSECURE", "1")],
        None,
    );
    let stderr3 = String::from_utf8_lossy(&insecure.stderr);
    assert!(
        insecure.status.success(),
        "GLASSY_INSECURE=1 should allow missing SHA256SUMS:\n{stderr3}"
    );
    assert!(stderr3.contains("warn:"), "expected warning:\n{stderr3}");
    assert_eq!(
        run_stub(&install_dir.join("glassy")),
        "glassy-fixture unverified"
    );
}

#[test]
fn installer_repeat_upgrade_replaces_binary_atomically_without_leftovers() {
    let sb = InstallerSandbox::new("repeat");
    let install_dir = sb.root.join("bin");
    let install_dir_str = install_dir.display().to_string();

    for label in [
        "glassy-fixture v1",
        "glassy-fixture v2",
        "glassy-fixture v2",
    ] {
        let (asset, sha) = sb.write_asset(label);
        sb.write_sums(&format!("{sha}  {asset}\n"));
        let out = sb.run_installer(&[("INSTALL_DIR", &install_dir_str)], None);
        assert!(
            out.status.success(),
            "repeat install '{label}' failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(run_stub(&install_dir.join("glassy")), label);
    }

    let entries: Vec<String> = std::fs::read_dir(&install_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["glassy".to_string()],
        "repeat installs must leave zero stray staging files"
    );
}
