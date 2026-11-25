use std::path::Path;
use std::process::Command;

mod support;

fn project(path: &Path, source: &str) {
    std::fs::create_dir_all(path.join("src")).unwrap();
    std::fs::write(
        path.join("Cargo.toml"),
        "[package]\nname='scope-fixture'\nversion='0.0.0'\nedition='2021'\n",
    )
    .unwrap();
    std::fs::write(path.join("src/main.rs"), source).unwrap();
}

fn mbx(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mbx"));
    command.env_clear();
    // rustc's MSVC discovery needs the Visual Studio/SDK environment as well
    // as PATH. Without it Git's unrelated link.exe can win resolution.
    #[cfg(windows)]
    for (name, value) in std::env::vars_os() {
        let key = name.to_string_lossy().to_ascii_uppercase();
        if !key.starts_with("MBX_")
            && !matches!(
                key.as_str(),
                "RUSTC_WRAPPER"
                    | "RUSTC_WORKSPACE_WRAPPER"
                    | "RUSTDOC"
                    | "CARGO_TARGET_DIR"
                    | "CARGO_INCREMENTAL"
                    | "CARGO"
            )
        {
            command.env(name, value);
        }
    }
    for name in [
        "PATH",
        "HOME",
        "RUSTUP_HOME",
        "CARGO_HOME",
        "CARGO",
        "RUSTUP_TOOLCHAIN",
        "SystemRoot",
        "TEMP",
        "TMP",
        "TMPDIR",
    ] {
        if let Some(value) = std::env::var_os(name) {
            let key = if cfg!(windows) && name == "PATH" {
                "Path"
            } else {
                name
            };
            command.env(key, value);
        }
    }
    support::isolate_host(&mut command);
    command
        .current_dir(root)
        .env("MBX_CACHE_DIR", root.join("cache"))
        .env("MBX_LINKER", "system")
        .env("CI", "1")
        .env("MBX_SUMMARY", "off");
    command
}

/// Separate fixtures keep a successful direct build from masking a nested
/// build that writes its output into the parent's target directory.
#[test]
fn nested_test_builds_match_plain_cargo_target_directories() {
    for setting in [
        None,
        Some("relative-target"),
        Some("absolute"),
        Some("flag"),
    ] {
        for managed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let root_path = root.path().canonicalize().unwrap();
            project(
                &root_path,
                r#"
fn main() {
    let _ = scope_fixture::helper();
}
#[test]
fn nested_build() {
    assert_eq!(scope_fixture::helper(), 1);
    use std::{path::PathBuf, process::Command};
    let guest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("guest");
    let target = std::env::var_os("CARGO_TARGET_DIR");
    let expected = std::env::var_os("EXPECTED_CALLER_TARGET");
    let expected_dir = expected.clone().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("target"));
    let artifact = guest.join(expected_dir).join("debug/libnested_guest.rlib");
    // Force the child to produce the artifact even on a warm parent build.
    if artifact.exists() { std::fs::remove_file(&artifact).unwrap(); }
    for cargo in [std::ffi::OsString::from("cargo"), std::env::var_os("CARGO").unwrap()] {
        let output = Command::new(cargo).args(["build", "--offline", "--manifest-path"])
            .arg(guest.join("Cargo.toml")).current_dir(&guest).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(artifact.is_file(), "missing {}: {output:?}", artifact.display());
        std::fs::remove_file(&artifact).unwrap();
    }
    assert_eq!(target, expected);
}
"#,
            );
            // A library crate gives pass 2 a non-linking rlib compile to hit
            // even on hosts whose system linker is a Nix cc-wrapper that mbx
            // deliberately refuses to cache.
            std::fs::write(
                root_path.join("src/lib.rs"),
                "pub fn helper() -> usize { 1 }\n",
            )
            .unwrap();
            let guest = root_path.join("guest");
            std::fs::create_dir_all(guest.join("src")).unwrap();
            std::fs::write(
                guest.join("Cargo.toml"),
                "[package]\nname='nested-guest'\nversion='0.0.0'\nedition='2021'\n[workspace]\n",
            )
            .unwrap();
            std::fs::write(guest.join("src/lib.rs"), "pub fn guest() {}\n").unwrap();
            let caller_target = setting.filter(|value| *value != "flag").map(|value| {
                if value == "absolute" {
                    root_path.join("absolute-target")
                } else {
                    value.into()
                }
            });
            let mut cold_report: Option<serde_json::Value> = None;
            for pass in 0..3 {
                if pass == 2 {
                    let target = root_path.join(if setting == Some("flag") {
                        Path::new("flag-target")
                    } else {
                        caller_target.as_deref().unwrap_or(Path::new("target"))
                    });
                    // Wipe compiled outputs without leaving a dangling Windows
                    // junction at the managed target directory.
                    std::fs::remove_dir_all(target.join("debug")).unwrap();
                }
                let mut command = mbx(&root_path);
                // The same shim/environment is used for both cases; disabling
                // mbx gives Cargo ownership of the entire plain control build.
                command
                    .env("MBX_CARGO_SHIM_MODE", "1")
                    .env("MBX_DISABLE", if managed { "0" } else { "1" })
                    .env("MBX_TARGET_ROOT", root_path.join("managed-targets"))
                    .env("MBX_STATS_REPORT", root_path.join("stats.json"))
                    .args(["test", "--offline"]);
                if setting == Some("flag") {
                    command.args(["--target-dir", "flag-target"]);
                }
                command.args(["--", "--nocapture"]);
                if let Some(target) = &caller_target {
                    command
                        .env("CARGO_TARGET_DIR", target)
                        .env("EXPECTED_CALLER_TARGET", target);
                }
                let output = command.output().unwrap();
                assert!(
                    output.status.success(),
                    "managed={managed}, target={caller_target:?}, pass={pass}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                if managed && pass == 0 {
                    cold_report = Some(
                        serde_json::from_slice(
                            &std::fs::read(root_path.join("stats.json")).unwrap(),
                        )
                        .unwrap(),
                    );
                }
                if managed && pass == 2 {
                    let cold = cold_report.as_ref().expect("pass 0 recorded stats");
                    let report: serde_json::Value = serde_json::from_slice(
                        &std::fs::read(root_path.join("stats.json")).unwrap(),
                    )
                    .unwrap();
                    fn bypass_counts(
                        stats: &serde_json::Value,
                    ) -> std::collections::BTreeMap<&str, u64> {
                        stats["bypasses"]
                            .as_object()
                            .expect("bypasses object")
                            .iter()
                            .map(|(reason, count)| (reason.as_str(), count.as_u64().unwrap()))
                            .collect()
                    }
                    let cold_bypasses = bypass_counts(cold);
                    let pass2_bypasses = bypass_counts(&report);
                    for (reason, &count) in &pass2_bypasses {
                        assert!(
                            matches!(
                                *reason,
                                "unportable-native-link"
                                    | "compiler-query"
                                    | "standard-input"
                                    | "rustdoc"
                            ),
                            "unexpected bypass {reason}={count} on pass 2: {report}"
                        );
                    }
                    let hits = report["hits"].as_u64().unwrap();
                    let misses = report["misses"].as_u64().unwrap();
                    let unconsulted = report["unconsulted"].as_u64().unwrap();
                    let unportable_links = pass2_bypasses
                        .get("unportable-native-link")
                        .copied()
                        .unwrap_or(0);
                    let cold_cacheable =
                        cold["misses"].as_u64().unwrap() + cold["unconsulted"].as_u64().unwrap();
                    let cold_unportable_links = cold_bypasses
                        .get("unportable-native-link")
                        .copied()
                        .unwrap_or(0);

                    // `cargo test` compiles 3 units for scope_fixture (lib rlib +
                    // lib test binary + bin test binary), and nested_build builds
                    // 1 unit for nested_guest (lib rlib) on pass 0. On pass 2,
                    // wiping `target/debug` always rebuilds scope_fixture's 3
                    // units, and also rebuilds nested_guest's rlib when both
                    // share the same absolute CARGO_TARGET_DIR.
                    const LINK_UNITS: u64 = 2;
                    const COLD_UNITS: u64 = 4;
                    let expected_rlibs: u64 = if setting == Some("absolute") { 2 } else { 1 };
                    let expected_total = expected_rlibs + LINK_UNITS;

                    assert_eq!(
                        cold_cacheable + cold_unportable_links,
                        COLD_UNITS,
                        "pass 0 must account for all 4 cold units: {cold}"
                    );
                    assert_eq!(misses, 0, "pass 2 must have zero misses: {report}");
                    assert_eq!(
                        unconsulted, 0,
                        "pass 2 must consult every cacheable unit: {report}"
                    );
                    assert!(
                        unportable_links == 0 || unportable_links == LINK_UNITS,
                        "only the {LINK_UNITS} test-binary links may bypass as unportable-native-link: {report}"
                    );
                    assert_eq!(
                        unportable_links, cold_unportable_links,
                        "pass 2 link bypasses must match pass 0: pass0={cold}, pass2={report}"
                    );
                    assert_eq!(
                        hits,
                        expected_total - unportable_links,
                        "pass 2 must hit every cacheable unit (and links on a cacheable linker): setting={setting:?}, pass0={cold}, pass2={report}"
                    );
                }
            }
        }
    }
}

/// Check fresh and warm builds report checkout-local executable paths, and
/// `cargo run` restores the caller's target setting before starting the program.
#[test]
fn build_artifact_paths_and_run_keep_caller_target_settings() {
    for explicit in [false, true] {
        let root = tempfile::Builder::new()
            .prefix("mbx target ")
            .tempdir()
            .unwrap();
        // Match Cargo's workspace spelling: resolve /var on macOS, but avoid
        // introducing the verbatim \\?\ prefix Cargo omits on Windows.
        let root = if cfg!(windows) {
            root.path().to_path_buf()
        } else {
            root.path().canonicalize().unwrap()
        };
        project(
            &root,
            r#"
fn main() {
    assert_eq!(std::env::var_os("CARGO_TARGET_DIR"), std::env::var_os("EXPECTED_TARGET"));
    assert!(std::env::var_os("MBX_SOCKET").is_none());
}
"#,
        );
        let target = if explicit { "caller target" } else { "target" };
        let command = || {
            let mut command = mbx(&root);
            if explicit {
                command
                    .env("CARGO_TARGET_DIR", target)
                    .env("EXPECTED_TARGET", target);
            }
            command
        };
        for _ in 0..2 {
            let output = command()
                .args(["build", "--offline", "--message-format=json"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let executable = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find_map(|value| value["executable"].as_str().map(std::path::PathBuf::from))
                .unwrap();
            assert!(
                executable.starts_with(root.join(target)),
                "{}",
                executable.display()
            );
            assert!(executable.is_file());
            let output = command().args(["run", "--offline"]).output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn cargo_run_restores_settings_before_starting_application() {
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        r#"
fn main() {
    for key in ["MBX_SOCKET", "MBX_BUILD", "MBX_SESSION_RESTORE", "MBX_SESSION_LEASE", "MBX_LAUNCH_CAPTURE", "MBX_WORKSPACE_ROOT", "MBX_TARGET_DIR", "RUSTDOC", "RUSTC_WRAPPER", "CARGO_TARGET_DIR"] {
        assert!(std::env::var_os(key).is_none(), "{key} leaked");
    }
    assert_eq!(std::env::var("CARGO_INCREMENTAL").unwrap(), "1");
    assert_eq!(std::env::var("MBX_VERIFY").unwrap(), "0");
    let path: Vec<_> = std::env::split_paths(&std::env::var_os("PATH").unwrap()).collect();
    let expected: Vec<_> = std::env::split_paths(&std::env::var_os("EXPECTED_PATH").unwrap()).collect();
    assert!(path.ends_with(&expected));
    assert!(!std::env::var("CARGO").unwrap().is_empty());
    assert_eq!(std::env::args().nth(1).unwrap(), "argument with spaces");
    println!("application started");
    std::process::exit(23);
}
"#,
    );
    let output = mbx(root.path())
        .env("CARGO_INCREMENTAL", "1")
        .env("MBX_VERIFY", "0")
        .env("EXPECTED_PATH", std::env::var_os("PATH").unwrap())
        .env("MBX_CARGO_SHIM_MODE", "1")
        .env("RUSTFLAGS", "-C prefer-dynamic")
        .args([
            "--color",
            "never",
            "run",
            "--offline",
            "--",
            "argument with spaces",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(23),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("application started"));
}

#[cfg(unix)]
#[test]
fn cargo_run_preserves_configured_runner_and_wrapper() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        r#"
fn main() {
    assert!(std::env::var_os("MBX_SOCKET").is_none());
    assert!(std::env::var("RUSTC_WRAPPER").unwrap().ends_with("caller-wrapper"));
    assert_eq!(std::env::var("RUNNER_ARGUMENT").unwrap(), "runner arg");
}
"#,
    );
    let wrapper = root.path().join("caller-wrapper");
    std::fs::write(&wrapper, "#!/bin/sh\nexec \"$@\"\n").unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let runner = root.path().join("caller-runner");
    std::fs::write(
        &runner,
        "#!/bin/sh\nexport RUNNER_ARGUMENT=\"$1\"\nshift\nexec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir(root.path().join(".cargo")).unwrap();
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[target.'cfg(unix)']\nrunner = ['./caller-runner', 'runner arg']\n",
    )
    .unwrap();
    let output = mbx(root.path())
        .env("RUSTC_WRAPPER", wrapper)
        .args(["run", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Real-Cargo selection passes over an mbx shim (docs/setup.md, "Verify plain
/// Cargo"), so `mbx run` starts the real Cargo itself even with a shim-mode
/// `cargo` first on PATH, and the build runs in the run's session: build
/// scripts see its socket and lease, and the shim never runs.
#[cfg(unix)]
#[test]
fn mbx_run_passes_over_a_cargo_shim_and_builds_in_its_session() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        r#"
fn main() {
    assert!(std::env::var_os("MBX_SOCKET").is_none());
    assert!(std::env::var_os("MBX_SESSION_RESTORE").is_none());
    assert!(std::env::var_os("MBX_SESSION_LEASE").is_none());
    assert!(std::env::var_os("MBX_LAUNCH_FORWARD").is_none());
    let path: Vec<_> = std::env::split_paths(&std::env::var_os("PATH").unwrap()).collect();
    let expected: Vec<_> = std::env::split_paths(&std::env::var_os("EXPECTED_PATH").unwrap()).collect();
    assert!(path.ends_with(&expected), "{path:?} does not end with {expected:?}");
}
"#,
    );
    std::fs::write(
        root.path().join("build.rs"),
        r#"
fn main() {
    assert!(std::env::var_os("MBX_SOCKET").is_some());
    assert!(std::env::var_os("MBX_SESSION_LEASE").is_some());
    assert!(std::env::var_os("MBX_SESSION_RESTORE").is_some());
    assert!(std::env::var_os("MBX_LAUNCH_FORWARD").is_none());
}
"#,
    )
    .unwrap();
    let bin = root.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let shim = bin.join("cargo");
    let ran = root.path().join("shim-ran");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\n: > '{}'\nexport MBX_CARGO_SHIM_MODE=1 MBX_CARGO_SHIM_PATH=\"$0\"\nexec \"$TEST_MBX\" \"$@\"\n",
            ran.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Put the real toolchain after our shim, keeping any host shim out of
    // Cargo selection while still retaining the tools needed by the linker.
    let cargo = std::path::PathBuf::from(std::env::var_os("CARGO").unwrap());
    let path = std::env::join_paths(
        [bin, cargo.parent().unwrap().to_path_buf()]
            .into_iter()
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = mbx(root.path())
        .env_remove("CARGO")
        .env("PATH", &path)
        .env("EXPECTED_PATH", &path)
        .env("TEST_MBX", env!("CARGO_BIN_EXE_mbx"))
        .args(["run", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!ran.exists(), "mbx run selected the shim as real Cargo");
}

#[cfg(unix)]
#[test]
fn an_absolute_cargo_shim_run_inside_a_build_script_has_its_own_launch() {
    use std::os::unix::fs::PermissionsExt;
    for forwarded in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        project(
            &nested,
            r#"
fn main() {
    assert!(std::env::var_os("MBX_SOCKET").is_none());
    assert!(std::env::var_os("MBX_LAUNCH_FORWARD").is_none());
    std::fs::write(std::env::var_os("NESTED_RESULT").unwrap(), "nested ran").unwrap();
}
"#,
        );
        std::fs::write(
            nested.join("build.rs"),
            r#"
fn main() {
    assert_ne!(std::env::var("MBX_LAUNCH_CAPTURE").unwrap(), std::env::var("OUTER_CAPTURE").unwrap());
    assert_ne!(std::env::var("MBX_SOCKET").unwrap(), std::env::var("OUTER_SOCKET").unwrap());
}
"#,
        )
        .unwrap();
        project(
            root.path(),
            r#"
fn main() {
    assert!(std::env::var_os("MBX_SOCKET").is_none());
    assert!(std::env::var_os("MBX_LAUNCH_FORWARD").is_none());
    std::fs::write(std::env::var_os("OUTER_RESULT").unwrap(), "outer ran").unwrap();
}
"#,
        );
        std::fs::write(
            root.path().join("build.rs"),
            r#"
fn main() {
    let output = std::process::Command::new(std::env::var_os("TEST_CARGO_SHIM").unwrap())
        .args(["run", "--offline"])
        .current_dir(std::env::var_os("NESTED_PROJECT").unwrap())
        .env("OUTER_CAPTURE", std::env::var_os("MBX_LAUNCH_CAPTURE").unwrap())
        .env("OUTER_SOCKET", std::env::var_os("MBX_SOCKET").unwrap())
        .output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(std::env::var_os("NESTED_RESULT").unwrap()).unwrap(), "nested ran");
}
"#,
        )
        .unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let shim = bin.join("cargo");
        std::fs::write(
            &shim,
            "#!/bin/sh\nexport MBX_CARGO_SHIM_MODE=1 MBX_CARGO_SHIM_PATH=\"$0\"\nexec \"$TEST_MBX\" \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cargo = std::path::PathBuf::from(std::env::var_os("CARGO").unwrap());
        let path = std::env::join_paths(
            [bin, cargo.parent().unwrap().to_path_buf()]
                .into_iter()
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let outer_result = root.path().join("outer-result");
        let nested_result = root.path().join("nested-result");
        let mut command = mbx(root.path());
        command
            .env("PATH", path)
            .env("TEST_MBX", env!("CARGO_BIN_EXE_mbx"))
            .env("TEST_CARGO_SHIM", &shim)
            .env("NESTED_PROJECT", &nested)
            .env("NESTED_RESULT", &nested_result)
            .env("OUTER_RESULT", &outer_result)
            .args(["run", "--offline"]);
        if forwarded {
            command.env_remove("CARGO");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "forwarded={forwarded}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&nested_result).unwrap(),
            "nested ran"
        );
        assert_eq!(std::fs::read_to_string(&outer_result).unwrap(), "outer ran");
    }
}

#[cfg(unix)]
fn run_application_daemon_outlives_session(daemon_delay: std::time::Duration) {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    let root = tempfile::tempdir().unwrap();
    let other = root.path().join("other");
    project(&other, "fn main() {}\n");
    if !daemon_delay.is_zero() {
        std::fs::write(
            other.join("build.rs"),
            format!(
                "fn main() {{ std::thread::sleep(std::time::Duration::from_millis({})); }}\n",
                daemon_delay.as_millis()
            ),
        )
        .unwrap();
    }
    project(
        root.path(),
        r#"
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("daemon") {
        assert!(UnixStream::connect(env!("OUTER_SOCKET")).is_err(), "session still alive at application launch");
        Command::new(std::env::current_exe().unwrap()).arg("daemon").args(&args[1..])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        return;
    }
    let mut stream = UnixStream::connect(&args[4]).unwrap();
    let mut go = [0u8; 1];
    stream.read_exact(&mut go).unwrap();
    assert_eq!(&go, b"g");
    assert!(std::env::var_os("MBX_SOCKET").is_none());
    assert!(std::env::var_os("RUSTC_WRAPPER").is_none());
    for key in ["MBX_CARGO_SHIM_DEPTH", "MBX_CARGO_SHIM_CHAIN", "MBX_CARGO_SHIM_NOTE", "MBX_CARGO_SHIM_PROBES"] {
        assert!(std::env::var_os(key).is_none(), "build guard leaked into application: {key}");
    }
    let output = Command::new(&args[2]).args(["check", "--offline"])
        .current_dir(&args[3]).env("MBX_LOG", "debug").output().unwrap();
    if !output.status.success() {
        let _ = write!(
            stream,
            "daemon check failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    if output.stderr.is_empty() {
        let _ = write!(stream, "daemon check produced empty stderr");
        return;
    }
    stream.write_all(b"independent build captured").unwrap();
}
"#,
    );
    std::fs::write(root.path().join("build.rs"),
        "fn main() { println!(\"cargo:rustc-env=OUTER_SOCKET={}\", std::env::var(\"MBX_SOCKET\").unwrap()); }\n").unwrap();
    let sock_parent = std::env::var_os("MBX_SESSION_ROOT")
        .filter(|root| !root.is_empty())
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").filter(|root| !root.is_empty()))
        .unwrap_or_else(|| "/tmp".into());
    let sock_dir = tempfile::Builder::new()
        .prefix("mbx-d-")
        .tempdir_in(sock_parent)
        .unwrap();
    let sock_path = sock_dir.path().join("s.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let output = mbx(root.path())
        .args(["run", "--offline", "--", env!("CARGO_BIN_EXE_mbx")])
        .arg(&other)
        .arg(&sock_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Block on the daemon's socket connection, release it once `mbx run` has
    // exited, then wait on socket EOF for the daemon's independent build.
    let (mut stream, _) = listener.accept().unwrap();
    stream.write_all(b"g").unwrap();
    let mut contents = String::new();
    stream.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "independent build captured");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Checking scope-fixture"));
}

#[cfg(unix)]
#[test]
fn a_nested_application_daemon_does_not_inherit_the_outer_cargo_guard() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("nested");
    let other = root.path().join("other");
    project(root.path(), "fn main() {}\n");
    project(&other, "fn main() {}\n");
    project(
        &nested,
        r#"
use std::process::{Command, Stdio};
fn main() {
    for key in ["MBX_CARGO_SHIM_DEPTH", "MBX_CARGO_SHIM_CHAIN", "MBX_CARGO_SHIM_NOTE", "MBX_CARGO_SHIM_PROBES"] {
        assert!(std::env::var_os(key).is_none(), "nested application inherited {key}");
    }
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("daemon") {
        let log = std::fs::File::create(std::path::Path::new(&args[4]).with_extension("stderr")).unwrap();
        Command::new(std::env::current_exe().unwrap()).arg("daemon").args(&args[1..])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).spawn().unwrap();
        return;
    }
    std::fs::write(&args[5], "waiting for outer invocation").unwrap();
    for _ in 0..1200 {
        if std::path::Path::new(&args[4]).exists() { break; }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(std::path::Path::new(&args[4]).exists());
    std::fs::write(&args[5], "running independent build").unwrap();
    let output = Command::new(&args[2]).args(["check", "--offline"])
        .current_dir(&args[3]).output().unwrap();
    if !output.status.success() { std::fs::write(&args[5], format!("{output:?}")).unwrap(); }
    assert!(output.status.success(), "{output:?}");
    std::fs::write(&args[5], "nested independent build captured").unwrap();
}
"#,
    );
    std::fs::write(root.path().join("build.rs"), r#"
fn main() {
    let status = std::process::Command::new(std::env::var_os("TEST_SHIM").unwrap())
        .args(["run", "--offline", "--manifest-path"]).arg(std::env::var_os("NESTED_MANIFEST").unwrap())
        .arg("--").arg(std::env::var_os("TEST_MBX").unwrap())
        .arg(std::env::var_os("OTHER_PROJECT").unwrap())
        .arg(std::env::var_os("DAEMON_GATE").unwrap()).arg(std::env::var_os("DAEMON_RESULT").unwrap())
        .status().unwrap();
    assert!(status.success());
}
"#).unwrap();
    let shim = root.path().join("cargo-wrapper");
    std::fs::write(
        &shim,
        "#!/bin/sh\nMBX_CARGO_SHIM_MODE=1 exec \"$TEST_MBX\" \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gate = root.path().join("outer-exited");
    let result = root.path().join("result");
    let output = mbx(root.path())
        .env("TEST_SHIM", &shim)
        .env("TEST_MBX", env!("CARGO_BIN_EXE_mbx"))
        .env("NESTED_MANIFEST", nested.join("Cargo.toml"))
        .env("OTHER_PROJECT", &other)
        .env("DAEMON_GATE", &gate)
        .env("DAEMON_RESULT", &result)
        .args(["check", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::write(&gate, "go").unwrap();
    let mut contents = String::new();
    for _ in 0..1200 {
        contents = std::fs::read_to_string(&result).unwrap_or_default();
        if contents == "nested independent build captured" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        contents,
        "nested independent build captured",
        "daemon stderr: {}",
        std::fs::read_to_string(result.with_extension("stderr")).unwrap_or_default()
    );
}

#[cfg(unix)]
#[test]
fn application_daemon_outlives_session_and_captures_an_independent_build() {
    run_application_daemon_outlives_session(std::time::Duration::ZERO);
}

#[cfg(unix)]
#[test]
fn application_daemon_outlives_session_when_captured_build_exceeds_ten_seconds() {
    run_application_daemon_outlives_session(std::time::Duration::from_secs(11));
}

#[test]
fn stale_session_recovers_original_environment_before_building() {
    use std::ffi::OsString;
    let root = tempfile::tempdir().unwrap();
    project(root.path(), "fn main() {}\n");
    std::fs::write(
        root.path().join("build.rs"),
        r#"
fn main() {
    assert!(!std::env::var("MBX_SOCKET").unwrap().contains("missing-session"));
    assert!(std::env::var("MBX_WORKSPACE_ROOT").unwrap().contains(".tmp"));
}
"#,
    )
    .unwrap();
    let restore: Vec<(OsString, Option<OsString>)> = [
        "MBX_SOCKET",
        "MBX_SESSION_LEASE",
        "MBX_SESSION_RESTORE",
        "RUSTC_WRAPPER",
        "MBX_WORKSPACE_ROOT",
    ]
    .into_iter()
    .map(|key| (key.into(), None))
    .collect();
    let output = mbx(root.path())
        .env("MBX_SOCKET", "missing-session")
        .env("MBX_SESSION_LEASE", root.path().join("missing-owner"))
        .env(
            "MBX_SESSION_RESTORE",
            serde_json::to_string(&restore).unwrap(),
        )
        .env("RUSTC_WRAPPER", "missing-wrapper")
        .env("MBX_WORKSPACE_ROOT", "wrong-workspace")
        .args(["check", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn command_line_runner_override_uses_original_environment() {
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        "fn main() { assert!(std::env::var_os(\"MBX_SOCKET\").is_none()); }\n",
    );
    let output = mbx(root.path())
        .args([
            "run",
            "--offline",
            "--config",
            "target.'cfg(unix)'.runner = ['env', 'CALLER_RUNNER=1']",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn nested_build_orchestrators_keep_the_live_session() {
    use std::os::unix::fs::PermissionsExt;
    for orchestrator in ["watch", "nextest"] {
        let root = tempfile::tempdir().unwrap();
        project(root.path(), "fn main() {}\n");
        std::fs::write(
            root.path().join("build.rs"),
            r#"
fn main() {
    assert_eq!(std::env::var("MBX_SOCKET").unwrap(), std::env::var("EXPECTED_SOCKET").unwrap());
    assert_eq!(std::env::var("MBX_BUILD").unwrap(), std::env::var("EXPECTED_BUILD").unwrap());
}
"#,
        )
        .unwrap();
        let program = root.path().join(format!("cargo-{orchestrator}"));
        std::fs::write(&program, "#!/bin/sh\nexport EXPECTED_SOCKET=\"$MBX_SOCKET\" EXPECTED_BUILD=\"$MBX_BUILD\"\nMBX_CARGO_SHIM_MODE=1 exec \"$TEST_MBX\" check --offline\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths(
            std::iter::once(root.path().to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let output = mbx(root.path())
            .env("PATH", path)
            .env("TEST_MBX", env!("CARGO_BIN_EXE_mbx"))
            .arg(orchestrator)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{orchestrator}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// nextest's `-j` is its test-thread count, and an alias that names nextest
/// must be read as nextest: only `--build-jobs` limits the build's permits.
#[cfg(unix)]
#[test]
fn nextest_test_threads_do_not_limit_build_permits_through_an_alias() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    project(root.path(), "fn main() {}\n");
    std::fs::create_dir_all(root.path().join(".cargo")).unwrap();
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[alias]\nnt = \"nextest run\"\n",
    )
    .unwrap();
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let program = bin.join("cargo-nextest");
    std::fs::write(
        &program,
        "#!/bin/sh\nprintf '%s' \"$MBX_SCHED_BUILD_SLOTS\" > \"$SLOTS_FILE\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let slots = root.path().join("slots");
    let local_slots = std::thread::available_parallelism()
        .map_or(1, |cpus| cpus.get())
        .min(8);
    for (typed, expected) in [
        (&["nextest", "run", "-j", "1"][..], local_slots),
        (&["nt", "-j", "1"], local_slots),
        (&["nt", "--test-threads=1"], local_slots),
        (&["nt", "--build-jobs", "2"], local_slots.min(2)),
    ] {
        let _ = std::fs::remove_file(&slots);
        let output = mbx(root.path())
            .env("PATH", &path)
            .env("SLOTS_FILE", &slots)
            .env("MBX_SCHEDULER", "1")
            .env("MBX_SCHEDULER_CPUS", "8")
            .args(typed)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{typed:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&slots).unwrap(),
            expected.to_string(),
            "{typed:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn long_tmpdir_session_uses_explicit_root() {
    use mbx_cache_core::{AGENT_PROTOCOL_VERSION, AgentRequest, AgentResponse};
    use std::io::{BufRead, Write};
    if let Some(expected_parent) = std::env::var_os("MBX_TEST_SESSION_PROBE") {
        let socket = std::env::var_os("MBX_SOCKET").unwrap();
        assert_eq!(
            Path::new(&socket).parent().unwrap().parent(),
            Some(Path::new(&expected_parent)),
            "{socket:?}"
        );
        assert!(socket.len() < 104, "{socket:?}");
        let staging = std::env::var_os("MBX_STAGING_DIR").unwrap();
        assert_eq!(
            Path::new(&staging).parent().unwrap().parent(),
            Some(Path::new(&expected_parent))
        );
        assert!(Path::new(&staging).is_dir());
        let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
        serde_json::to_writer(
            &mut stream,
            &AgentRequest::Hello {
                protocol: AGENT_PROTOCOL_VERSION,
                client_version: env!("CARGO_PKG_VERSION").into(),
            },
        )
        .unwrap();
        stream.write_all(b"\n").unwrap();
        let mut response = String::new();
        std::io::BufReader::new(stream)
            .read_line(&mut response)
            .unwrap();
        assert!(matches!(
            serde_json::from_str::<AgentResponse>(&response).unwrap(),
            AgentResponse::Hello {
                protocol: AGENT_PROTOCOL_VERSION,
                ..
            }
        ));
        return;
    }
    let parent = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_else(|| "/tmp".into());
    let directory = tempfile::Builder::new()
        .prefix("mbx-test-")
        .tempdir_in(parent)
        .unwrap();
    let padding = 90usize
        .checked_sub(directory.path().as_os_str().len() + 1)
        .unwrap();
    let temporary = directory.path().join("t".repeat(padding));
    std::fs::create_dir(&temporary).unwrap();
    for session_root in [Some(directory.path()), None, Some(Path::new(""))] {
        let mut command = mbx(directory.path());
        command
            .env("MBX_CC", "1")
            .env("MBX_TEST_SESSION_PROBE", directory.path())
            .args(["exec", "--"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "long_tmpdir_session_uses_explicit_root",
                "--nocapture",
            ]);
        let explicit_root = session_root.is_some_and(|root| !root.as_os_str().is_empty());
        command.env(
            "TMPDIR",
            if explicit_root {
                &temporary
            } else {
                directory.path()
            },
        );
        match session_root {
            Some(root) => command.env("MBX_SESSION_ROOT", root),
            None => command.env_remove("MBX_SESSION_ROOT"),
        };
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "session root {session_root:?}: {output:?}"
        );
        assert!(
            std::fs::read_dir(directory.path())
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("mbx-session-")),
            "session directory survived shutdown"
        );
    }
}

#[cfg(unix)]
#[test]
fn isolate_host_preserves_short_session_root_under_long_tmpdir() {
    const INNER_ENV: &str = "MBX_TEST_ISOLATE_HOST_SESSION_ROOT_INNER";
    const PROBE_ENV: &str = "MBX_TEST_ISOLATE_HOST_SESSION_ROOT_PROBE";
    if let Some(expected_root) = std::env::var_os(PROBE_ENV) {
        let socket = std::env::var_os("MBX_SOCKET").expect("session must export MBX_SOCKET");
        assert_eq!(
            Path::new(&socket).parent().unwrap().parent(),
            Some(Path::new(&expected_root)),
            "session socket did not use preserved MBX_SESSION_ROOT: {socket:?}"
        );
        assert!(socket.len() < 104, "{socket:?}");
        return;
    }
    if let Some(expected_root) = std::env::var_os(INNER_ENV) {
        let cache = Path::new(&expected_root).join("cache");
        // Both integration-test isolation styles must preserve MBX_SESSION_ROOT:
        // inheriting env (tests/build.rs) and env_clear + whitelist (tests/session_scope.rs).
        let mut inherited = Command::new(env!("CARGO_BIN_EXE_mbx"));
        support::isolate_host(&mut inherited);
        inherited
            .env("MBX_CACHE_DIR", &cache)
            .env("MBX_SUMMARY", "off");

        let cleared = mbx(Path::new(&expected_root));

        for (label, mut command) in [("inherited", inherited), ("cleared", cleared)] {
            let output = command
                .env(PROBE_ENV, &expected_root)
                .env_remove(INNER_ENV)
                .args(["exec", "--"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "isolate_host_preserves_short_session_root_under_long_tmpdir",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{label} isolate_host failed ({}): stdout={} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        return;
    }

    let parent = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_else(|| "/tmp".into());
    let short_root = tempfile::Builder::new()
        .prefix("mbx-sr-")
        .tempdir_in(parent)
        .unwrap();
    let padding = 90usize
        .checked_sub(short_root.path().as_os_str().len() + 1)
        .unwrap();
    let long_tmpdir = short_root.path().join("t".repeat(padding));
    std::fs::create_dir(&long_tmpdir).unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "isolate_host_preserves_short_session_root_under_long_tmpdir",
            "--nocapture",
        ])
        .env(INNER_ENV, short_root.path())
        .env("TMPDIR", &long_tmpdir)
        .env("MBX_SESSION_ROOT", short_root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "inner test failed ({}): stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
#[cfg(unix)]
#[test]
fn launch_preserves_non_unicode_environment_and_temporary_paths_with_spaces() {
    use std::os::unix::ffi::OsStringExt;
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        r#"
use std::os::unix::ffi::OsStrExt;
fn main() { assert_eq!(std::env::var_os("OPAQUE").unwrap().as_bytes(), b"\xff"); }
"#,
    );
    let temporary = tempfile::Builder::new()
        .prefix("mbx space ")
        .tempdir_in("/tmp")
        .unwrap();
    let output = mbx(root.path())
        .env_remove("MBX_SESSION_ROOT")
        .env("TMPDIR", temporary.path())
        .env("MBX_CC", "0")
        .env("OPAQUE", std::ffi::OsString::from_vec(vec![255]))
        .args(["run", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn scheduled_test_binaries_hold_a_permit_and_keep_the_configured_runner() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        r#"
fn main() {}
#[test]
fn scheduled() {
    // Long enough to be measured, and idle: the suite keeps one core busy
    // at most, which the next default-width run is weighed by.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(std::env::var("RUNNER_ARGUMENT").unwrap(), "runner arg");
    let leases = std::path::Path::new(&std::env::var_os("MBX_CACHE_DIR").unwrap())
        .join("scheduler/leases");
    let held: Vec<String> = std::fs::read_dir(&leases)
        .map(|entries| {
            entries
                .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
                .collect()
        })
        .unwrap_or_default();
    match std::env::var("EXPECTED_WEIGHT").ok() {
        Some(weight) => {
            assert_eq!(held.len(), 1, "only this test holds a permit: {held:?}");
            assert!(held[0].contains(&format!("\"weight\":{weight},")), "{held:?}");
            // Builds this test starts are charged to its permit, and find
            // the caller's runners rather than the shim.
            assert_eq!(std::env::var("MBX_SCHEDULER").unwrap(), "0");
            assert_eq!(std::env::var("MBX_SCHED_DIR").unwrap(), "");
            assert!(std::env::var_os("MBX_TEST_RUNNERS").is_none());
            for (name, value) in std::env::vars() {
                assert!(!value.contains("mbx-test-runner"), "{name}={value}");
            }
        }
        None => {
            assert!(held.is_empty(), "{held:?}");
            assert!(std::env::var_os("MBX_SCHEDULER").is_none());
        }
    }
}
"#,
    );
    // The library's own, empty test binary finishes at once and is recorded
    // as one core, so it must not share the ledger name of the binary under
    // test.
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='scope-fixture'\nversion='0.0.0'\nedition='2021'\n\n[lib]\nname='scope_lib'\n",
    )
    .unwrap();
    // Rustdoc runs doctests through the same runner; they hold no permit.
    std::fs::write(
        root.path().join("src/lib.rs"),
        r#"
/// ```
/// let leases = std::path::Path::new(&std::env::var_os("MBX_CACHE_DIR").unwrap())
///     .join("scheduler/leases");
/// let held = std::fs::read_dir(&leases).map(|entries| entries.count()).unwrap_or(0);
/// assert_eq!(held, 0, "a doctest holds no permit");
/// ```
pub fn documented() {}
"#,
    )
    .unwrap();
    let runner = root.path().join("caller-runner");
    std::fs::write(
        &runner,
        "#!/bin/sh\nexport RUNNER_ARGUMENT=\"$1\"\nshift\nexec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir(root.path().join(".cargo")).unwrap();
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[target.'cfg(unix)']\nrunner = ['./caller-runner', 'runner arg']\n",
    )
    .unwrap();
    let local_slots = std::thread::available_parallelism()
        .map_or(1, |cpus| cpus.get())
        .min(8);
    let unmeasured = local_slots.div_ceil(2).to_string();
    let explicit = local_slots.min(3).to_string();
    for (tests, harness, expected) in [
        (
            Some("1"),
            &["--test-threads=3"][..],
            Some(explicit.as_str()),
        ),
        // Half of the locally usable permits until this binary has been measured,
        (Some("1"), &[][..], Some(unmeasured.as_str())),
        (None, &[][..], None),
        // then the one core the idle suite was measured using.
        (Some("1"), &[][..], Some("1")),
    ] {
        let mut command = mbx(root.path());
        command
            .env("MBX_SCHEDULER_CPUS", "8")
            .env("MBX_SCHEDULER_MEMORY", "none")
            .args(["test", "--offline", "--"])
            .args(harness);
        if let Some(tests) = tests {
            command.env("MBX_SCHEDULER_TESTS", tests);
        }
        if let Some(expected) = expected {
            command.env("EXPECTED_WEIGHT", expected);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{tests:?} {harness:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // Cargo hands the test's package to the runner, and the measured history
    // is kept under it rather than under the bare binary name.
    let ledger = std::fs::read_to_string(root.path().join("cache/scheduler/memory.json")).unwrap();
    assert!(
        ledger.contains("scope-fixture/scope_fixture [test]\":1"),
        "{ledger}"
    );
}

#[cfg(unix)]
#[test]
fn a_test_binary_that_finishes_in_under_a_second_is_weighed_one_core() {
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        r#"
fn main() {}
#[test]
fn quick() {
    let leases = std::path::Path::new(&std::env::var_os("MBX_CACHE_DIR").unwrap())
        .join("scheduler/leases");
    let held: Vec<String> = std::fs::read_dir(&leases)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    let weight = std::env::var("EXPECTED_WEIGHT").unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(held[0].contains(&format!("\"weight\":{weight},")), "{held:?}");
}
"#,
    );
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='scope-fixture'\nversion='0.0.0'\nedition='2021'\n\n[lib]\nname='scope_lib'\n",
    )
    .unwrap();
    std::fs::write(root.path().join("src/lib.rs"), "").unwrap();
    // Unmeasured, the suite asks for half of the locally usable permits;
    // one run that ends well under a second records it as a single core.
    let local_slots = std::thread::available_parallelism()
        .map_or(1, |cpus| cpus.get())
        .min(8);
    let unmeasured = local_slots.div_ceil(2).to_string();
    for expected in [unmeasured.as_str(), "1"] {
        let output = mbx(root.path())
            .env("MBX_SCHEDULER_CPUS", "8")
            .env("MBX_SCHEDULER_MEMORY", "none")
            .env("MBX_SCHEDULER_TESTS", "1")
            .env("EXPECTED_WEIGHT", expected)
            .args(["test", "--offline"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "expected weight {expected}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn cargo_run_reads_an_empty_rustc_wrapper_as_none() {
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        "fn main() { println!(\"application started\"); }",
    );
    std::fs::create_dir_all(root.path().join(".cargo")).unwrap();
    // A `cfg()` section makes the runner lookup ask rustc for the target's cfg,
    // and an empty wrapper is how a workspace cancels one it inherits.
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        r#"[target.'cfg(all(windows, target_env = "msvc"))']
rustflags = ["-C", "target-feature=+crt-static"]

[target.'cfg(target_os = "macos")']
rustflags = ["-C", "split-debuginfo=unpacked"]

[build]
rustc-wrapper = ""
"#,
    )
    .unwrap();

    let output = mbx(root.path())
        .args(["run", "--offline"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("application started"));
}

#[cfg(unix)]
#[test]
fn scheduled_test_binaries_hold_a_permit_with_an_empty_rustc_wrapper() {
    let root = tempfile::tempdir().unwrap();
    project(
        root.path(),
        r#"
fn main() {}
#[test]
fn scheduled() {
    let leases = std::path::Path::new(&std::env::var_os("MBX_CACHE_DIR").unwrap())
        .join("scheduler/leases");
    let held = std::fs::read_dir(&leases).map(|entries| entries.count()).unwrap_or(0);
    assert_eq!(held, 1, "this test should hold a permit");
}
"#,
    );
    std::fs::create_dir(root.path().join(".cargo")).unwrap();
    // The runner lookup that schedules tests evaluates `cfg()` sections by
    // asking rustc, and an emptied wrapper used to make that lookup fail. It
    // fails quietly, so a passing `cargo test` alone would not show it: the
    // tests just ran without a permit.
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        r#"[target.'cfg(all(windows, target_env = "msvc"))']
rustflags = ["-C", "target-feature=+crt-static"]

[build]
rustc-wrapper = ""
"#,
    )
    .unwrap();

    let output = mbx(root.path())
        .env("MBX_SCHEDULER_CPUS", "8")
        .env("MBX_SCHEDULER_MEMORY", "none")
        .env("MBX_SCHEDULER_TESTS", "1")
        .args(["test", "--offline"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A Cargo that `mbx exec` runs, as CMake runs `cargo build` for an FFI crate,
/// inherits the exec session's socket but no rustc wrapper. The Cargo shim
/// must start its own session there rather than join one that caches nothing.
#[cfg(unix)]
#[test]
fn cargo_shim_under_mbx_exec_caches_its_compilations() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().canonicalize().unwrap();
    // A library, because a binary links through exec's `cc` shim and keys its
    // link differently from a build run directly.
    project(&root_path, "");
    std::fs::remove_file(root_path.join("src/main.rs")).unwrap();
    std::fs::write(
        root_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 7 }\n",
    )
    .unwrap();
    let bin = root_path.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let shim = bin.join("cargo");
    std::fs::write(
        &shim,
        "#!/bin/sh\nexport MBX_CARGO_SHIM_MODE=1 MBX_CARGO_SHIM_PATH=\"$0\"\nexec \"$TEST_MBX\" \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cargo = std::path::PathBuf::from(std::env::var_os("CARGO").unwrap());
    let path = std::env::join_paths(
        [bin, cargo.parent().unwrap().to_path_buf()]
            .into_iter()
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // The exec session must exist for the test to mean anything: without a
    // C compiler on PATH, exec runs the command with no session at all.
    let output = mbx(&root_path)
        .env_remove("CARGO")
        .env("PATH", &path)
        .env("TEST_MBX", env!("CARGO_BIN_EXE_mbx"))
        .env("MBX_GC_AUTO", "0")
        .env("CARGO_TARGET_DIR", root_path.join("under-exec"))
        .args([
            "exec",
            "sh",
            "-c",
            "test \"$MBX_EXEC_SESSION\" = 1 && cargo build --offline",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // A fresh target directory must restore what the nested build published.
    let report = root_path.join("stats.json");
    let output = mbx(&root_path)
        .env("MBX_GC_AUTO", "0")
        .env("MBX_CARGO_SHIM_MODE", "1")
        .env("MBX_STATS_REPORT", &report)
        .env("CARGO_TARGET_DIR", root_path.join("direct"))
        .args(["build", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert!(report["hits"].as_u64().unwrap() > 0, "{report}");
}
