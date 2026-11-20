//! Run a Cargo extension with a scoped handoff to its child Cargo.
//!
//! Cargo mixes the path of `RUSTC_WORKSPACE_WRAPPER` into the `-C metadata`
//! and `-C extra-filename` of every workspace member, and `cargo-clippy` names
//! that wrapper `clippy-driver` beside its own executable path. On macOS that
//! path is the one Cargo ran, not the file behind it. Every installation of a
//! toolchain therefore set every member's arguments apart, and with them the
//! invocation a prediction is recorded under: a Nix or devenv profile's link,
//! the next build of that profile, and a second derivation of the same
//! toolchain that only adds targets, such as the profile a land gate runs in.
//! Each linted every member as though nothing had run before, with nothing to
//! look up, although the driver it ran was the same file byte for byte.
//!
//! Cargo keeps a bare program name as it is given, hashes that name, and runs
//! it from `PATH`. Before Cargo starts a `clippy`, mbx places a `cargo-clippy`
//! first on Cargo's `PATH` that runs the one Cargo would have run, with `CARGO`
//! naming a second script. `cargo-clippy` starts Cargo through `CARGO` with the
//! driver it chose in `RUSTC_WORKSPACE_WRAPPER`. When the `clippy-driver` on
//! `PATH` is that same file, the script hands Cargo the bare name instead, so
//! every installation hashes the same name while each runs its own driver. Any
//! other driver, such as a rustup toolchain's behind a proxy on `PATH`, keeps
//! the path `cargo-clippy` gave it. mbx keys the driver by its identity and the
//! toolchain parts a compilation uses, never by where it is installed.
//!
//! The route is POSIX shell, so it exists only on Unix.
//!
//! Zigbuild uses the same `CARGO` handoff after it assigns the target's
//! compiler, linker and archiver. The child wraps only the C/C++ compiler
//! paths, using the existing session and passing the rest through unchanged.

use eyre::{Result, WrapErr as _};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const CARGO_CLIPPY: &str = "cargo-clippy";
/// The Cargo that started `cargo-clippy`, held while `CARGO` names the route.
const REAL_CARGO_ENV: &str = "MBX_CLIPPY_CARGO";
const ZIGBUILD_CARGO_ENV: &str = "MBX_ZIGBUILD_CARGO";
const ZIGBUILD_SHIMS_ENV: &str = "MBX_ZIGBUILD_CC_SHIMS";
const ZIGBUILD_CARGO_SHIM: &str = "mbx-zigbuild-cargo";

/// The script `cargo-clippy` starts as Cargo. A variable already in the
/// environment stays exported when it is assigned.
const CARGO_SCRIPT: &str = "#!/bin/sh
if driver=$(command -v clippy-driver) && [ \"$driver\" -ef \"$RUSTC_WORKSPACE_WRAPPER\" ]; then
  RUSTC_WORKSPACE_WRAPPER=clippy-driver
fi
CARGO=$MBX_CLIPPY_CARGO
unset MBX_CLIPPY_CARGO
exec \"$CARGO\" \"$@\"
";

/// Put a route to a Cargo extension ahead of Cargo's ordinary search.
pub(super) struct ExternalCargoRoute {
    bin: PathBuf,
    zigbuild_shims: Option<PathBuf>,
    implicit_home_bin: Option<PathBuf>,
}

impl ExternalCargoRoute {
    pub(super) fn prepare(
        arguments: &[String],
        directory: &Path,
        native_shims: Option<&Path>,
        environment: &BTreeMap<String, String>,
    ) -> Result<Option<Self>> {
        let (command, program) = match super::launch::cargo_subcommand(arguments) {
            Some("clippy") => ("clippy", CARGO_CLIPPY),
            Some("zigbuild") => ("zigbuild", "cargo-zigbuild"),
            _ => return Ok(None),
        };
        let zigbuild = command == "zigbuild";
        let cargo_home = super::launch::cargo_home(
            &std::env::current_dir()?,
            &super::launch::current_environment(),
        );
        let path = configured_path(environment);
        let Some(installed) = cargo_extension(program, path.as_deref(), cargo_home.as_deref())
        else {
            return Ok(None);
        };
        // Cargo tries an unlisted CARGO_HOME/bin before PATH. List it
        // explicitly for discovery, then restore the extension's PATH.
        let implicit_home_bin = cargo_home
            .as_deref()
            .filter(|_| zigbuild)
            .map(|home| home.join("bin"))
            .filter(|bin| installed.parent() == Some(bin))
            .filter(|bin| {
                !path
                    .as_deref()
                    .is_some_and(|path| std::env::split_paths(path).any(|entry| entry == *bin))
            });
        let directory = directory.join(command);
        if zigbuild {
            std::fs::create_dir(&directory)?;
            let child = crate::session::install_shim_named(
                &std::env::current_exe()?,
                &directory,
                ZIGBUILD_CARGO_SHIM,
                crate::session::ShimLink::Tracking,
            )?;
            let mut restore_path = Vec::new();
            if implicit_home_bin.is_some() {
                if let Some(path) = &path {
                    restore_path.extend_from_slice(b"export PATH=");
                    push_quoted(&mut restore_path, path);
                    restore_path.push(b'\n');
                } else {
                    restore_path.extend_from_slice(b"unset PATH\n");
                }
            }
            install_route(
                &directory,
                program,
                &installed,
                &child,
                ZIGBUILD_CARGO_ENV,
                &restore_path,
            )?;
        } else {
            install(&directory, &installed)
                .wrap_err_with(|| format!("failed to route Clippy to {}", installed.display()))?;
        }
        Ok(Some(Self {
            bin: directory.join("bin"),
            zigbuild_shims: native_shims.filter(|_| zigbuild).map(Path::to_path_buf),
            implicit_home_bin,
        }))
    }

    /// Put the route first on the `PATH` Cargo gets.
    pub(super) fn environment(&self, environment: &mut BTreeMap<String, String>) -> Result<()> {
        let path = configured_path(environment).unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(self.bin.clone())
                .chain(self.implicit_home_bin.iter().cloned())
                .chain(std::env::split_paths(&path)),
        )?;
        environment.insert("PATH".into(), path.to_string_lossy().into_owned());
        if let Some(shims) = &self.zigbuild_shims {
            environment.insert(
                ZIGBUILD_SHIMS_ENV.into(),
                shims.to_string_lossy().into_owned(),
            );
        }
        Ok(())
    }
}

fn configured_path(environment: &BTreeMap<String, String>) -> Option<OsString> {
    environment
        .get("PATH")
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"))
}

/// The extension Cargo would run: from `cargo_home`'s `bin` first when
/// `PATH` does not list that directory, then from `PATH` in order.
fn cargo_extension(name: &str, path: Option<&OsStr>, cargo_home: Option<&Path>) -> Option<PathBuf> {
    let listed = path.map_or_else(Vec::new, |path| std::env::split_paths(path).collect());
    let unlisted_home = cargo_home
        .map(|home| home.join("bin"))
        .filter(|bin| !listed.contains(bin));
    unlisted_home
        .into_iter()
        .chain(listed)
        .map(|directory| directory.join(name))
        .find(|candidate| super::blaze::is_executable(candidate))
}

/// Write `directory/bin/cargo-clippy`, which runs `installed` with `CARGO`
/// naming `directory/cargo`, and that [`CARGO_SCRIPT`].
fn install(directory: &Path, installed: &Path) -> Result<()> {
    let cargo = directory.join("cargo");
    install_route(
        directory,
        CARGO_CLIPPY,
        installed,
        &cargo,
        REAL_CARGO_ENV,
        &[],
    )?;
    write_executable(&cargo, CARGO_SCRIPT.as_bytes())
}

fn install_route(
    directory: &Path,
    name: &str,
    installed: &Path,
    cargo: &Path,
    real_cargo_env: &str,
    prelude: &[u8],
) -> Result<()> {
    let mut route = b"#!/bin/sh\n".to_vec();
    route.extend_from_slice(prelude);
    route.extend_from_slice(
        format!("export {real_cargo_env}=\"${{CARGO:-cargo}}\" CARGO=").as_bytes(),
    );
    push_quoted(&mut route, cargo.as_os_str());
    route.extend_from_slice(b"\nexec ");
    push_quoted(&mut route, installed.as_os_str());
    route.extend_from_slice(b" \"$@\"\n");
    std::fs::create_dir_all(directory.join("bin"))?;
    write_executable(&directory.join("bin").join(name), &route)
}

/// cargo-zigbuild honors CARGO for the Cargo command it spawns after assigning
/// its tools. Reuse the enclosing session; only that child needs the new pins.
pub(super) fn zigbuild_dispatch(name: &OsStr) -> Option<std::process::ExitCode> {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, ExitCode};

    if name != ZIGBUILD_CARGO_SHIM {
        return None;
    }
    let Some(cargo) = std::env::var_os(ZIGBUILD_CARGO_ENV) else {
        eprintln!("mbx[error]: cargo-zigbuild handoff has no real Cargo");
        return Some(ExitCode::FAILURE);
    };
    let mut command = Command::new(cargo);
    command
        .args(std::env::args_os().skip(1))
        .env_remove(ZIGBUILD_CARGO_ENV)
        .env_remove(ZIGBUILD_SHIMS_ENV);
    // Zig can change its system headers and its observable compiler stderr
    // after selecting a wrapper. Neither is described by the wrapper bytes.
    // Do not restore the outer build-script result either: that would skip
    // all compiler invocations, including the flag probes that read stderr.
    if let Some(name) = ["ZIG_LIB_DIR", "ZIG_LIBC", "ZIG_VERBOSE_CC"]
        .into_iter()
        .find(|name| std::env::var_os(name).is_some())
    {
        command
            .env(crate::session::CC_PASSTHROUGH_ENV, "1")
            .env(crate::session::BUILD_SCRIPT_EXECUTION_ENV, "0");
        eprintln!("mbx[warning]: cargo-zigbuild native caching bypassed for {name}");
    } else if let Some(shims) = std::env::var_os(ZIGBUILD_SHIMS_ENV) {
        match crate::session::zigbuild_compilers(Path::new(&shims)) {
            Ok(environment) => {
                command.envs(environment);
            }
            Err(error) => {
                eprintln!("mbx[warning]: cargo-zigbuild C compiler caching unavailable: {error:#}");
            }
        }
    }
    let error = command.exec();
    eprintln!("mbx[error]: failed to execute cargo-zigbuild's Cargo: {error}");
    Some(ExitCode::FAILURE)
}

/// `value` as one single-quoted shell word.
fn push_quoted(script: &mut Vec<u8>, value: &OsStr) {
    use std::os::unix::ffi::OsStrExt as _;

    script.push(b'\'');
    for &byte in value.as_bytes() {
        if byte == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(byte);
        }
    }
    script.push(b'\'');
}

fn write_executable(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(path)?
        .write_all(contents)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executable(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn joined(directories: &[&Path]) -> OsString {
        std::env::join_paths(directories).unwrap()
    }

    #[test]
    fn cargo_searches_an_unlisted_home_first_and_path_in_order() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profile/bin");
        let other = root.path().join("other/bin");
        let home = root.path().join("cargo-home");
        for directory in [&profile, &other, &home.join("bin")] {
            executable(&directory.join(CARGO_CLIPPY), "#!/bin/sh\n");
        }

        assert_eq!(
            cargo_extension(
                CARGO_CLIPPY,
                Some(&joined(&[&profile, &other])),
                Some(&home)
            ),
            Some(home.join("bin").join(CARGO_CLIPPY))
        );
        assert_eq!(
            cargo_extension(
                CARGO_CLIPPY,
                Some(&joined(&[&profile, &home.join("bin"), &other])),
                Some(&home)
            ),
            Some(profile.join(CARGO_CLIPPY))
        );
        assert_eq!(
            cargo_extension(CARGO_CLIPPY, Some(&joined(&[&other, &profile])), None),
            Some(other.join(CARGO_CLIPPY))
        );
        assert_eq!(
            cargo_extension(CARGO_CLIPPY, Some(&joined(&[root.path()])), None),
            None
        );
    }

    /// Run the route as Cargo would, with a `cargo-clippy` that hands Cargo the
    /// `clippy-driver` beside itself, and report what the real Cargo received.
    fn routed(path_driver: impl Fn(&Path, &Path)) -> String {
        let root = tempfile::tempdir().unwrap();
        let toolchain = root.path().join("it's a toolchain/bin");
        executable(
            &toolchain.join(CARGO_CLIPPY),
            "#!/bin/sh\nRUSTC_WORKSPACE_WRAPPER=\"$(dirname \"$0\")/clippy-driver\" exec \"$CARGO\" check \"$@\"\n",
        );
        executable(&toolchain.join("clippy-driver"), "#!/bin/sh\n");
        let profile = root.path().join("profile/bin");
        std::fs::create_dir_all(&profile).unwrap();
        path_driver(&toolchain, &profile);
        let real_cargo = root.path().join("real/cargo");
        executable(
            &real_cargo,
            "#!/bin/sh\nprintf '%s|%s|%s|' \"$RUSTC_WORKSPACE_WRAPPER\" \"$CARGO\" \"${MBX_CLIPPY_CARGO-unset}\"\nprintf '%s ' \"$@\"\n",
        );
        let route = root.path().join("session/clippy");
        install(&route, &toolchain.join(CARGO_CLIPPY)).unwrap();

        let output = std::process::Command::new(route.join("bin").join(CARGO_CLIPPY))
            .args(["--workspace", "a b"])
            .env("CARGO", &real_cargo)
            .env(
                "PATH",
                joined(&[
                    &route.join("bin"),
                    &profile,
                    Path::new("/usr/bin"),
                    Path::new("/bin"),
                ]),
            )
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .replace(&real_cargo.display().to_string(), "<cargo>")
            .replace(&toolchain.display().to_string(), "<toolchain>")
    }

    #[test]
    fn the_driver_on_path_is_handed_to_cargo_by_its_bare_name() {
        let linked = routed(|toolchain, profile| {
            std::os::unix::fs::symlink(
                toolchain.join("clippy-driver"),
                profile.join("clippy-driver"),
            )
            .unwrap();
        });
        assert_eq!(linked, "clippy-driver|<cargo>|unset|check --workspace a b ");
    }

    #[test]
    fn another_driver_on_path_leaves_cargo_clippy_s_choice() {
        let other = routed(|_, profile| {
            executable(&profile.join("clippy-driver"), "#!/bin/sh\n");
        });
        assert_eq!(
            other,
            "<toolchain>/clippy-driver|<cargo>|unset|check --workspace a b "
        );
        let absent = routed(|_, _| {});
        assert_eq!(
            absent,
            "<toolchain>/clippy-driver|<cargo>|unset|check --workspace a b "
        );
    }
}
