use super::{cargo_with_command, find_files, mbx_command, write_project};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

fn executable(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn zigbuild_passes_through_unpinned_driver_environment_at_both_cache_layers() {
    let root = tempfile::tempdir().unwrap();
    let cargo_home = root.path().join("cargo-home");
    let bin = cargo_home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    executable(
        &bin.join("cargo-zigbuild"),
        "#!/bin/sh\ntest \"$1\" = zigbuild && shift || exit 1\n\
         cargo=$CARGO\nunset CARGO\nexport CC_fixture_linux=\"$ZIG_TEST_DRIVER\"\nexec \"$cargo\" build \"$@\"\n",
    );
    let driver = bin.join("target-cc");
    executable(
        &driver,
        "#!/bin/sh\nif [ \"${1-}\" = -v ]; then exec cc \"$@\"; fi\n\
         if [ \"${ZIG_LIB_DIR+x}\" ]; then printf 'selected Zig lib %s\\n' \"$ZIG_LIB_DIR\"; fi\n\
         if [ \"${ZIG_LIBC+x}\" ]; then printf 'selected Zig libc %s\\n' \"$ZIG_LIBC\"; fi\n\
         if [ \"${ZIG_VERBOSE_CC+x}\" ]; then printf 'zig cc command\\n' >&2; fi\n\
         exec cc \"$@\"\n",
    );
    let cache = root.path().join("cache");
    for (name, override_) in [
        ("first", None),
        ("second", None),
        (
            "lib-dir",
            Some((
                "ZIG_LIB_DIR",
                "toolchain-A",
                "selected Zig lib toolchain-A\n",
            )),
        ),
        (
            "libc",
            Some(("ZIG_LIBC", "toolchain-B", "selected Zig libc toolchain-B\n")),
        ),
        ("verbose", Some(("ZIG_VERBOSE_CC", "1", "zig cc command\n"))),
        (
            "cc-disabled",
            Some(("ZIG_VERBOSE_CC", "1", "zig cc command\n")),
        ),
        (
            "cargo-config",
            Some(("ZIG_LIBC", "config-libc", "selected Zig libc config-libc\n")),
        ),
    ] {
        let project = root.path().join(name).join("zigbuild-fixture");
        write_project(&project);
        std::fs::write(project.join("probe.c"), "int fixture(void) { return 1; }\n").unwrap();
        std::fs::write(
            project.join("build.rs"),
            r#"
use std::{env, fs, path::PathBuf, process::Command};
fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let cc = env::var_os("CC_fixture_linux").unwrap();
    let result = Command::new(cc).args(["-c", "probe.c", "-o"]).arg(out.join("probe.o"))
        .output().unwrap();
    assert!(result.status.success());
    fs::write(out.join("compiler.stdout"), result.stdout).unwrap();
    fs::write(out.join("compiler.stderr"), result.stderr).unwrap();
    println!("cargo:rerun-if-changed=probe.c");
    println!("cargo:rerun-if-env-changed=CC_fixture_linux");
}
"#,
        )
        .unwrap();
        let target = project.join("target");
        let mut command = mbx_command();
        if let Some(session_root) = std::env::var_os("MBX_SESSION_ROOT") {
            command.env("MBX_SESSION_ROOT", session_root);
        }
        for variable in ["ZIG_LIB_DIR", "ZIG_LIBC", "ZIG_VERBOSE_CC"] {
            command.env_remove(variable);
        }
        if let Some((variable, value, _)) = override_ {
            if name == "cargo-config" {
                let config = project.join(".cargo");
                std::fs::create_dir(&config).unwrap();
                std::fs::write(
                    config.join("config.toml"),
                    format!("[env]\n{variable} = \"{value}\"\n"),
                )
                .unwrap();
            } else {
                command.env(variable, value);
            }
        }
        let (_, output) = cargo_with_command(
            command,
            &project,
            &cache,
            &root.path().join(format!("{name}.json")),
            &[
                "zigbuild",
                "--offline",
                "--target-dir",
                target.to_str().unwrap(),
            ],
            &[
                ("CARGO_HOME", cargo_home.to_str().unwrap()),
                ("ZIG_TEST_DRIVER", driver.to_str().unwrap()),
                ("MBX_CC", if name == "cc-disabled" { "0" } else { "1" }),
            ],
        );
        let out = |file| {
            let files = find_files(&target, |p| p.ends_with(file));
            assert_eq!(files.len(), 1, "{name}: {files:?}");
            std::fs::read_to_string(&files[0]).unwrap()
        };
        let (stdout, stderr) = (out("compiler.stdout"), out("compiler.stderr"));
        let sessions = find_files(&cache.join("actions/sessions/v1"), |p| {
            p.extension().is_some_and(|x| x == "jsonl")
        });
        let events = std::fs::read_to_string(sessions.last().unwrap()).unwrap();
        let hit = |unit| {
            events
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .any(|event| event["crate_name"] == unit && event["outcome"]["kind"] == "hit")
        };
        assert_eq!(
            hit("fixture build script"),
            name == "second",
            "{name}: wrong build-script reuse"
        );
        if let Some((variable, _, expected)) = override_ {
            assert!(
                !hit("cc:probe.c"),
                "{name}: reused an object with different compiler behavior"
            );
            if name != "cargo-config" {
                assert!(
                    output.contains(&format!(
                        "cargo-zigbuild native caching bypassed for {variable}"
                    )),
                    "{name}: missing bypass explanation"
                );
            }
            let actual = if variable == "ZIG_VERBOSE_CC" {
                &stderr
            } else {
                &stdout
            };
            assert!(actual.contains(expected), "{name}: {actual:?}");
        } else {
            assert!(!stdout.contains("selected Zig") && !stderr.contains("zig cc command"));
        }
    }
}
