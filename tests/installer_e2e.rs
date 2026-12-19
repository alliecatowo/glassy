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
        let base_url = format!("file://{}/", self.fixture.display());
        let mut env = Vec::with_capacity(extra_env.len() + 2);
        env.push(("GLASSY_TAG", "v0.6.2-fixture"));
        env.push(("GLASSY_DOWNLOAD_BASE_URL", base_url.as_str()));
        env.extend_from_slice(extra_env);
        self.run_installer_raw(&env, path_override)
    }

    fn run_installer_raw(&self, extra_env: &[(&str, &str)], path_override: Option<&str>) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/install.sh");
        let mut cmd = Command::new("bash");
        cmd.arg(&script);
        cmd.env("HOME", &self.home);
        cmd.env_remove("GLASSY_TAG");
        cmd.env_remove("GLASSY_DOWNLOAD_BASE_URL");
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

fn find_standard_tool(name: &str) -> PathBuf {
    let mut dirs: Vec<PathBuf> = vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")];
    if let Some(path_var) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_var).filter(|p| p.is_absolute()));
    }
    for fallback in ["/usr/local/bin", "/opt/homebrew/bin"] {
        dirs.push(PathBuf::from(fallback));
    }
    for dir in dirs {
        let candidate = dir.join(name);
        if matches!(
            std::fs::metadata(&candidate),
            Ok(meta) if meta.is_file() && (meta.permissions().mode() & 0o111) != 0
        ) {
            return candidate;
        }
    }
    panic!("required standard tool not found: {name}");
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

/// Runs the README's `INSTALL_DIR` one-liner itself (issue #100): an assignment
/// on `curl`'s side of the pipe never reaches the script.
#[test]
fn readme_install_dir_override_reaches_the_piped_script() {
    let sb = InstallerSandbox::new("readme-pipe");
    let (asset, sha) = sb.write_asset("glassy-fixture piped");
    sb.write_sums(&format!("{sha}  {asset}\n"));

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let readme = std::fs::read_to_string(manifest.join("README.md")).expect("read README.md");
    let documented = readme
        .lines()
        .find(|line| line.starts_with("curl ") && line.contains("INSTALL_DIR="))
        .expect("README documents an INSTALL_DIR one-liner");

    // Swap the download for the local script, drop `sudo`, and redirect the
    // system directory into the sandbox. Paths go through env vars for quoting.
    let fetch =
        "curl -fsSL https://raw.githubusercontent.com/alliecatowo/glassy/main/scripts/install.sh";
    assert!(
        documented.contains(fetch),
        "unexpected command: {documented}"
    );
    assert!(
        documented.contains("INSTALL_DIR=/usr/local/bin "),
        "unexpected command: {documented}"
    );
    let command = documented
        .replace(fetch, "cat \"$SCRIPT\"")
        .replace("sudo ", "")
        .replace("INSTALL_DIR=/usr/local/bin", "INSTALL_DIR=\"$DEST\"");

    let dest = sb.root.join("system bin");
    let out = Command::new("sh")
        .args(["-c", &command])
        .env("HOME", &sb.home)
        .env("SCRIPT", manifest.join("scripts/install.sh"))
        .env("DEST", &dest)
        .env("GLASSY_TAG", "v0.6.2-fixture")
        .env(
            "GLASSY_DOWNLOAD_BASE_URL",
            format!("file://{}/", sb.fixture.display()),
        )
        .env_remove("INSTALL_DIR")
        .env_remove("NO_MODIFY_PATH")
        .env_remove("GLASSY_INSECURE")
        .output()
        .expect("run documented command");
    assert!(
        out.status.success(),
        "documented command failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(run_stub(&dest.join("glassy")), "glassy-fixture piped");
    assert!(
        !sb.home.join(".local/bin/glassy").exists(),
        "override ignored: installed to the default directory"
    );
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

#[test]
fn installer_normalizes_trailing_slashes_for_path_and_install_output() {
    let sb = InstallerSandbox::new("slashes");
    let (asset, sha) = sb.write_asset("glassy-fixture slashes");
    sb.write_sums(&format!("{sha}  {asset}\n"));

    let dir = sb.root.join("custom-bin");
    let dir_str = dir.display().to_string();
    let expected_installed = format!("installed to {dir_str}/glassy");

    // Case 1: INSTALL_DIR has trailing slashes while PATH entry does not.
    let dir_with_slashes = format!("{dir_str}///");
    let path_without_slash = format!("{dir_str}:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin");
    let out1 = sb.run_installer(
        &[("INSTALL_DIR", &dir_with_slashes)],
        Some(&path_without_slash),
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        out1.status.success(),
        "install with trailing slashes in INSTALL_DIR failed:\nstdout:\n{stdout1}\nstderr:\n{stderr1}"
    );
    assert!(
        stdout1.contains(&expected_installed),
        "expected normalized install path '{expected_installed}' in stdout:\n{stdout1}"
    );
    assert!(
        !stdout1.contains("//glassy"),
        "install output must not contain double slashes:\n{stdout1}"
    );
    assert!(
        !stdout1.contains("is not on your PATH"),
        "must recognize normalized INSTALL_DIR on PATH:\n{stdout1}"
    );

    // Case 2: INSTALL_DIR has no trailing slash while PATH entry has one.
    let path_with_slash = format!("{dir_str}/:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin");
    let out2 = sb.run_installer(&[("INSTALL_DIR", &dir_str)], Some(&path_with_slash));
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        out2.status.success(),
        "install with trailing slash in PATH failed:\nstdout:\n{stdout2}\nstderr:\n{stderr2}"
    );
    assert!(
        stdout2.contains(&expected_installed),
        "expected normalized install path '{expected_installed}' in stdout:\n{stdout2}"
    );
    assert!(
        !stdout2.contains("//glassy"),
        "install output must not contain double slashes:\n{stdout2}"
    );
    assert!(
        !stdout2.contains("is not on your PATH"),
        "must recognize PATH entry with trailing slash:\n{stdout2}"
    );
    assert_eq!(run_stub(&dir.join("glassy")), "glassy-fixture slashes");
}

#[test]
fn installer_validates_tag_and_hints_v_prefix_on_missing_release() {
    let sb = InstallerSandbox::new("tag-validation");
    let install_dir = sb.root.join("bin");
    let install_dir_str = install_dir.display().to_string();

    // Even when a fixture asset exists, invalid tags must fail before any download.
    let (asset, sha) = sb.write_asset("glassy-fixture should-not-install");
    sb.write_sums(&format!("{sha}  {asset}\n"));

    for bad_tag in ["../escape", "v1.0?q=1", "v1 2"] {
        let out = sb.run_installer(
            &[("GLASSY_TAG", bad_tag), ("INSTALL_DIR", &install_dir_str)],
            None,
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "invalid tag '{bad_tag}' must be rejected"
        );
        assert!(
            stderr.contains("invalid GLASSY_TAG"),
            "expected invalid GLASSY_TAG error for '{bad_tag}', got:\n{stderr}"
        );
        assert!(
            !stdout.contains("Downloading binary"),
            "invalid tag '{bad_tag}' must fail before downloading:\n{stdout}"
        );
        assert!(!install_dir.join("glassy").exists());
    }

    // Missing asset with a tag lacking the leading 'v' prints a helpful hint.
    let empty_fixture = sb.root.join("empty-fixture");
    std::fs::create_dir_all(&empty_fixture).expect("create empty fixture dir");
    let empty_base_url = format!("file://{}/", empty_fixture.display());
    let out = sb.run_installer_raw(
        &[
            ("GLASSY_TAG", "0.6.2"),
            ("GLASSY_DOWNLOAD_BASE_URL", &empty_base_url),
            ("INSTALL_DIR", &install_dir_str),
        ],
        None,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "missing asset must fail, stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("Hint: release tags start with 'v' (e.g. GLASSY_TAG=v0.6.2)"),
        "expected leading-'v' hint in stderr:\n{stderr}"
    );
    assert!(!install_dir.join("glassy").exists());
}

#[test]
fn installer_latest_tag_curl_failure_prints_recovery_hint() {
    let sb = InstallerSandbox::new("latest-tag-fail");
    let shim_dir = sb.root.join("shim-bin");
    std::fs::create_dir_all(&shim_dir).expect("create shim dir");
    let curl_shim = shim_dir.join("curl");
    std::fs::write(&curl_shim, "#!/bin/sh\nexit 22\n").expect("write curl shim");
    std::fs::set_permissions(&curl_shim, std::fs::Permissions::from_mode(0o755))
        .expect("chmod curl shim");

    let path_with_shim = format!(
        "{}:/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin",
        shim_dir.display()
    );
    let out = sb.run_installer_raw(&[], Some(&path_with_shim));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "failing curl during latest tag lookup must exit non-zero"
    );
    assert!(
        stderr.contains("could not determine latest release tag — set GLASSY_TAG manually"),
        "expected recovery hint in stderr:\n{stderr}"
    );
}

#[test]
fn installer_cleans_stage_file_on_mv_failure_and_reports_uncreatable_dir() {
    let sb = InstallerSandbox::new("install-errors");
    let (asset, sha) = sb.write_asset("glassy-fixture err");
    sb.write_sums(&format!("{sha}  {asset}\n"));

    // (a) Uncreatable install directory (parent path component is a regular file).
    let blocker = sb.root.join("blocker");
    std::fs::write(&blocker, "not a directory\n").expect("write blocker file");
    let impossible_dir = blocker.join("bin");
    let impossible_dir_str = impossible_dir.display().to_string();
    let out_mkdir = sb.run_installer(&[("INSTALL_DIR", &impossible_dir_str)], None);
    let stderr_mkdir = String::from_utf8_lossy(&out_mkdir.stderr);
    assert!(
        !out_mkdir.status.success(),
        "uncreatable INSTALL_DIR must fail"
    );
    assert!(
        stderr_mkdir.contains("cannot create install directory")
            && stderr_mkdir.contains("INSTALL_DIR"),
        "expected cannot create install directory + INSTALL_DIR hint:\n{stderr_mkdir}"
    );

    // (b) Existing non-empty directory at target path -> stage file must be cleaned up.
    let custom_dir = sb.root.join("custom-dir");
    let conflicting_dir = custom_dir.join("glassy");
    std::fs::create_dir_all(&conflicting_dir).expect("create conflicting target dir");
    std::fs::write(conflicting_dir.join("keep"), "keep\n").expect("write sentinel file");
    let custom_dir_str = custom_dir.display().to_string();

    let out_mv = sb.run_installer(&[("INSTALL_DIR", &custom_dir_str)], None);
    let stderr_mv = String::from_utf8_lossy(&out_mv.stderr);
    assert!(
        !out_mv.status.success(),
        "conflicting target directory must fail, stdout:\n{}\nstderr:\n{stderr_mv}",
        String::from_utf8_lossy(&out_mv.stdout)
    );
    assert!(
        stderr_mv.contains("cannot replace existing target"),
        "expected cannot replace existing target error:\n{stderr_mv}"
    );

    let leftovers: Vec<String> = std::fs::read_dir(&custom_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("glassy.new."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "expected zero leftover stage files in custom_dir, found: {leftovers:?}"
    );
    assert!(
        conflicting_dir.join("keep").is_file(),
        "existing directory contents must not be clobbered"
    );
    let moved_inside: Vec<String> = std::fs::read_dir(&conflicting_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("glassy.new."))
        .collect();
    assert!(
        moved_inside.is_empty(),
        "stage file must not be moved inside conflicting directory: {moved_inside:?}"
    );
}

#[test]
fn installer_missing_hash_tool_refuses_by_default_and_never_claims_verified_with_insecure() {
    let sb = InstallerSandbox::new("no-hash-tool");
    let (asset, sha) = sb.write_asset("glassy-fixture no-hash");
    sb.write_sums(&format!("{sha}  {asset}\n"));

    let bin_no_hash = sb.root.join("bin-no-hash");
    std::fs::create_dir_all(&bin_no_hash).expect("create bin-no-hash");
    for tool in [
        "curl", "mktemp", "uname", "awk", "sed", "tr", "mkdir", "chmod", "install", "mv", "rm",
        "bash",
    ] {
        let target = find_standard_tool(tool);
        std::os::unix::fs::symlink(&target, bin_no_hash.join(tool))
            .unwrap_or_else(|e| panic!("symlink {tool} -> {}: {e}", target.display()));
    }

    let install_dir = sb.root.join("install-bin");
    let install_dir_str = install_dir.display().to_string();
    let restricted_path = bin_no_hash.display().to_string();

    // Without GLASSY_INSECURE=1: fails closed and does not install.
    let denied = sb.run_installer(&[("INSTALL_DIR", &install_dir_str)], Some(&restricted_path));
    let denied_stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(
        !denied.status.success(),
        "missing hash tool must fail closed by default"
    );
    assert!(
        denied_stderr.contains("sha256sum / shasum not found")
            && denied_stderr.contains("Refusing to install"),
        "expected fail-closed missing-hash-tool diagnostic:\n{denied_stderr}"
    );
    assert!(!install_dir.join("glassy").exists());

    // With GLASSY_INSECURE=1: succeeds with warning and NEVER claims checksum verified.
    let allowed = sb.run_installer(
        &[("INSTALL_DIR", &install_dir_str), ("GLASSY_INSECURE", "1")],
        Some(&restricted_path),
    );
    let allowed_stdout = String::from_utf8_lossy(&allowed.stdout);
    let allowed_stderr = String::from_utf8_lossy(&allowed.stderr);
    assert!(
        allowed.status.success(),
        "GLASSY_INSECURE=1 should allow install without hash tool:\nstdout:\n{allowed_stdout}\nstderr:\n{allowed_stderr}"
    );
    assert!(
        allowed_stderr.contains("continuing because GLASSY_INSECURE=1"),
        "expected GLASSY_INSECURE=1 warning in stderr:\n{allowed_stderr}"
    );
    assert!(
        !allowed_stdout.contains("checksum verified"),
        "must NEVER print 'checksum verified' when no hash tool ran:\n{allowed_stdout}"
    );
    assert_eq!(
        run_stub(&install_dir.join("glassy")),
        "glassy-fixture no-hash"
    );
}
