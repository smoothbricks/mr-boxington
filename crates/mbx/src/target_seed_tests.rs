use super::*;
use std::time::SystemTime;

/// The targets rustc names in these tests' donors.
fn triples() -> BTreeSet<String> {
    ["aarch64-apple-darwin", "aarch64-unknown-linux-gnu"]
        .map(str::to_owned)
        .into()
}

/// Seed a build's own profiles, outside any lane.
fn seed(
    view: &Path,
    profiles: &[PathBuf],
    packages: &BTreeSet<String>,
    donors: &[Donor],
) -> SeedOutcome {
    super::seed(view, Path::new(""), profiles, packages, &triples(), donors)
}

const LOCKFILE: &str = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["serde", "local"]

[[package]]
name = "local"
version = "0.1.0"

[[package]]
name = "serde"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"

[[package]]
name = "shared-name"
version = "0.1.0"

[[package]]
name = "shared-name"
version = "2.0.0"
source = "git+https://example.com/shared?rev=abc#abc"
"#;

#[test]
fn registry_packages_leave_out_every_name_a_path_package_uses() {
    assert_eq!(
        registry_packages(LOCKFILE, None),
        BTreeSet::from(["serde".to_owned()])
    );
    assert!(registry_packages("not toml [", None).is_empty());
}

const WORKSPACE_LOCKFILE: &str = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["dup 1.0.0", "local", "serde"]

[[package]]
name = "local"
version = "0.1.0"
dependencies = ["itoa"]

[[package]]
name = "tool"
version = "0.1.0"
dependencies = ["dup 2.0.0", "rand"]

[[package]]
name = "serde"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["serde_derive"]

[[package]]
name = "serde_derive"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "itoa"
version = "1.0.15"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "rand"
version = "0.9.2"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "dup"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["one"]

[[package]]
name = "dup"
version = "2.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["two"]

[[package]]
name = "one"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "two"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

/// A build reads only the units of the packages its own reach, so only those
/// are copied: AxE's `-p axe-vm-abi` depends on no registry package, and its
/// seed copied every one of the workspace's 1,500 registry units.
#[test]
fn registry_packages_are_those_the_named_packages_reach() {
    let names = |names: &[&str]| {
        names
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<BTreeSet<_>>()
    };
    let reached = |roots: &[&str]| registry_packages(WORKSPACE_LOCKFILE, Some(&names(roots)));

    assert_eq!(
        reached(&["app"]),
        names(&["dup", "itoa", "one", "serde", "serde_derive"])
    );
    assert_eq!(reached(&["tool"]), names(&["dup", "rand", "two"]));
    assert_eq!(
        reached(&["local", "tool"]),
        names(&["dup", "itoa", "rand", "two"])
    );
    let every = names(&["dup", "itoa", "one", "rand", "serde", "serde_derive", "two"]);
    assert_eq!(registry_packages(WORKSPACE_LOCKFILE, None), every);
    assert_eq!(
        reached(&["app", "missing"]),
        every,
        "a package the lockfile does not hold leaves nothing to reach from"
    );
}

#[test]
fn cargo_packages_are_the_packages_a_command_selects() {
    let selected = |words: &[&str]| {
        cargo_packages(
            &words
                .iter()
                .map(|word| word.to_string())
                .collect::<Vec<_>>(),
        )
        .map(|packages| packages.into_iter().collect::<Vec<_>>())
    };
    assert_eq!(selected(&["build"]), None);
    assert_eq!(
        selected(&[
            "run",
            "--quiet",
            "-p",
            "axe-vm-abi",
            "--bin",
            "x",
            "--",
            "-p",
            "other"
        ]),
        Some(vec!["axe-vm-abi".to_owned()])
    );
    assert_eq!(
        selected(&[
            "test",
            "--package=serde@1.0.228",
            "-pitoa",
            "--package",
            "rand:0.9.2"
        ]),
        Some(vec![
            "itoa".to_owned(),
            "rand".to_owned(),
            "serde".to_owned()
        ])
    );
    assert_eq!(
        selected(&[
            "build",
            "-p",
            "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.228"
        ]),
        Some(vec!["serde".to_owned()])
    );
    assert_eq!(selected(&["build", "-p", "app", "--workspace"]), None);
    assert_eq!(selected(&["build", "-p", "serde*"]), None);
    assert_eq!(
        selected(&["build", "-p", "https://github.com/example/app"]),
        None
    );
}

#[test]
fn profile_directories_follow_the_profile_and_targets() {
    let arguments = |words: &[&str]| {
        words
            .iter()
            .map(|word| word.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        profile_directories(&arguments(&["build"])),
        [PathBuf::from("debug")]
    );
    assert_eq!(
        profile_directories(&arguments(&["test"])),
        [PathBuf::from("debug")]
    );
    assert_eq!(
        profile_directories(&arguments(&["bench"])),
        [PathBuf::from("release")]
    );
    assert_eq!(
        profile_directories(&arguments(&["build", "--profile", "fast"])),
        [PathBuf::from("fast")]
    );
    assert_eq!(
        profile_directories(&arguments(&[
            "build",
            "--release",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--target=/specs/custom.json",
        ])),
        [
            PathBuf::from("release"),
            Path::new("aarch64-unknown-linux-gnu").join("release"),
            Path::new("custom").join("release"),
        ]
    );
}

/// Write a Cargo 1.100 unit with a fingerprint, a writable dep-info file,
/// and a read-only rlib like one restored from the store.
fn unit(profile: &Path, package: &str, hash: &str) -> PathBuf {
    let unit = profile.join("build").join(package).join(hash);
    std::fs::create_dir_all(unit.join("fingerprint")).unwrap();
    std::fs::create_dir_all(unit.join("out")).unwrap();
    std::fs::write(unit.join("fingerprint/lib-x"), b"0123456789abcdef").unwrap();
    std::fs::write(unit.join("out/x.d"), b"dep-info").unwrap();
    let rlib = unit.join("out/libx.rlib");
    std::fs::write(&rlib, b"rlib").unwrap();
    let mut permissions = std::fs::metadata(&rlib).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&rlib, permissions).unwrap();
    unit
}

fn donor(directory: &Path) -> Donor {
    Donor {
        directory: directory.to_path_buf(),
        workspace_root: PathBuf::from("/checkouts/donor"),
        updated_secs: SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    }
}

fn registry() -> BTreeSet<String> {
    BTreeSet::from(["serde".to_owned()])
}

#[test]
fn copies_registry_units_and_keeps_their_times() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join(".cargo-lock"), b"").unwrap();
    let serde = unit(&profile, "serde", "0123456789abcdef");
    unit(&profile, "local", "fedcba9876543210");
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::File::options()
        .write(true)
        .open(serde.join("out/x.d"))
        .unwrap()
        .set_modified(modified)
        .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert_eq!(outcome.donor, Some(PathBuf::from("/checkouts/donor")));
    let copied = to.path().join("debug/build/serde/0123456789abcdef");
    assert_eq!(
        std::fs::read(copied.join("fingerprint/lib-x")).unwrap(),
        b"0123456789abcdef"
    );
    assert_eq!(
        std::fs::metadata(copied.join("out/x.d"))
            .unwrap()
            .modified()
            .unwrap(),
        modified,
        "Cargo compares a unit's times with its dependencies'"
    );
    assert!(
        !to.path().join("debug/build/local").exists(),
        "a path package's unit is never copied"
    );
    assert_eq!(
        std::fs::read_dir(to.path().join("debug/build/serde"))
            .unwrap()
            .count(),
        1,
        "nothing staged is left behind"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let inode = |path: &Path| std::fs::metadata(path).unwrap().ino();
        assert_eq!(
            inode(&copied.join("out/libx.rlib")),
            inode(&serde.join("out/libx.rlib")),
            "a read-only store object is shared"
        );
        assert_ne!(
            inode(&copied.join("out/x.d")),
            inode(&serde.join("out/x.d")),
            "a writable file is copied, so a later build cannot change the donor's"
        );
    }
}

#[test]
fn a_profile_this_checkout_has_built_is_left_alone() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    std::fs::create_dir_all(&profile).unwrap();
    unit(&profile, "serde", "0123456789abcdef");
    std::fs::create_dir_all(to.path().join("debug/build")).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
    assert!(!to.path().join("debug/build/serde").exists());
}

#[test]
fn a_donor_without_cargo_1_100_units_is_skipped_for_the_next() {
    let old = tempfile::tempdir().unwrap();
    let new = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    // A pre-1.100 profile: units are spread across deps/ and .fingerprint/.
    std::fs::create_dir_all(old.path().join("debug/build/serde-0123456789abcdef")).unwrap();
    std::fs::create_dir_all(old.path().join("debug/.fingerprint/serde-0123456789abcdef")).unwrap();
    let profile = new.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(old.path()), donor(new.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
}

/// A seed can take minutes on a busy disk, so it never takes the donor's Cargo
/// lock: AxE's `-p axe-vm-abi` held another checkout's `debug/.cargo-lock` for
/// minutes while it copied, and that checkout's own build waited all of them.
#[test]
fn a_build_in_the_donor_never_waits_on_a_seed() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");
    let mut building = fslock::LockFile::open(&profile.join(".cargo-lock")).unwrap();
    assert!(building.try_lock().unwrap());

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
}

#[test]
fn a_profile_a_build_in_this_checkout_holds_is_not_seeded() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    std::fs::create_dir_all(to.path().join("debug")).unwrap();
    let mut building = fslock::LockFile::open(&to.path().join("debug/.cargo-lock")).unwrap();
    assert!(building.try_lock().unwrap());

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
    assert!(!to.path().join("debug/build").exists());
}

/// Cargo empties a unit's fingerprint before it rebuilds the unit, and rustc
/// gives each output it writes a new modification time, so a copy taken while
/// the donor rebuilds the unit reads as changed and is not published. A build
/// that only uses the unit moves its fingerprint's time under
/// `-Zmtime-on-use`, which leaves the copy good.
#[test]
fn a_copy_is_torn_only_when_the_unit_was_rebuilt_meanwhile() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let unit = unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    let fingerprint = unit.join("fingerprint");
    let before = file_contents(&fingerprint).unwrap();
    let mut read = Vec::new();
    let links = Links {
        source: &unit,
        destination: &to.path().join("unit"),
        donor: &donor(from.path()),
    };
    copy_tree(&unit, &to.path().join("staging"), &links, &mut read).unwrap();
    assert!(unchanged(&read, &fingerprint));

    let later = SystemTime::now() + Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(fingerprint.join("lib-x"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    assert_eq!(
        file_contents(&fingerprint).unwrap(),
        before,
        "a use is not a rebuild"
    );
    assert!(unchanged(&read, &fingerprint));

    std::fs::write(fingerprint.join("lib-x"), b"").unwrap();
    assert_ne!(
        file_contents(&fingerprint).unwrap(),
        before,
        "Cargo started a rebuild"
    );
    std::fs::File::options()
        .write(true)
        .open(unit.join("out/x.d"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    assert!(!unchanged(&read, &fingerprint), "rustc rewrote an output");
}

/// A directory below the target named for no target is not one of the
/// build's profiles: AxE's lints keep target directories of their own there
/// (`--target-dir target/cargo-lint`), and each first build of a checkout
/// copied all of theirs as well, minutes of copying no build was waiting on.
#[test]
fn a_target_directory_below_the_target_is_not_taken_for_a_triple() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    unit(
        &from.path().join("cargo-lint/debug"),
        "serde",
        "fedcba9876543210",
    );
    // Nor is a lint's own build a build of this profile.
    unit(
        &to.path().join("cargo-lint/debug"),
        "serde",
        "fedcba9876543210",
    );

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
}

/// A unit standing for a crate that rustc compiled in `build`: what it holds
/// differs between builds, as a crate hash can between two checkouts that
/// build the same registry unit.
fn compiled_in(profile: &Path, package: &str, hash: &str, build: &str) -> PathBuf {
    let unit = unit(profile, package, hash);
    std::fs::write(unit.join("out/compiled-in"), build).unwrap();
    unit
}

/// Which build compiled the unit at `unit` below `view`, if it is there.
fn compiled_by(view: &Path, unit: &str) -> Option<String> {
    std::fs::read_to_string(view.join(unit).join("out/compiled-in")).ok()
}

fn donor_named(directory: &Path, name: &str) -> Donor {
    Donor {
        workspace_root: Path::new("/checkouts").join(name),
        ..donor(directory)
    }
}

/// arc-swap's target unit reads the host profile's rustversion proc macro.
fn arc_swap_and_rustversion() -> BTreeSet<String> {
    BTreeSet::from(["arc-swap".to_owned(), "rustversion".to_owned()])
}

const RUSTVERSION: &str = "debug/build/rustversion/4c54d45ad42a6835";
const ARC_SWAP: &str = "aarch64-apple-darwin/debug/build/arc-swap/a6e3c4e34bae865c";

/// rustc names each dependency of a crate by the crate hash it had in the
/// build that compiled the crate, and two checkouts building the same
/// registry unit can give it different crate hashes. So arc-swap's target
/// unit from one checkout beside rustversion's host unit from another is
/// fresh to Cargo and fails in rustc with E0463 "can't find crate for
/// `arc_swap`": SmoothBricks' gate, 2026-10-31, built from units copied from
/// AxE's train5, which had taken them from two checkouts the same way. A
/// donor in the middle of a build still gives every profile, all of them its
/// own.
#[test]
fn a_busy_donor_gives_every_profile_from_itself() {
    let busy = tempfile::tempdir().unwrap();
    let idle = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    for (from, build) in [(&busy, "busy"), (&idle, "idle")] {
        let (host, target) = (
            from.path().join("debug"),
            from.path().join("aarch64-apple-darwin/debug"),
        );
        compiled_in(&host, "rustversion", "4c54d45ad42a6835", build);
        compiled_in(&target, "arc-swap", "a6e3c4e34bae865c", build);
    }
    // A build holds the newest donor's host profile but not its target's.
    let mut building = fslock::LockFile::open(&busy.path().join("debug/.cargo-lock")).unwrap();
    assert!(building.try_lock().unwrap());

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &arc_swap_and_rustversion(),
        &[
            donor_named(busy.path(), "busy"),
            donor_named(idle.path(), "idle"),
        ],
    );

    assert_eq!(outcome.donor, Some(PathBuf::from("/checkouts/busy")));
    assert_eq!(compiled_by(to.path(), RUSTVERSION).as_deref(), Some("busy"));
    assert_eq!(
        compiled_by(to.path(), ARC_SWAP).as_deref(),
        Some("busy"),
        "arc-swap compiled against one checkout's rustversion was copied beside another's"
    );
}

/// The donor that gives any profile gives them all, even when it has nothing
/// usable for one: a dependency Cargo then compiles here is newer than the
/// copies that read it, so Cargo rebuilds those, where a copy from another
/// checkout keeps its older time and passes as their dependency.
#[test]
fn a_donor_that_gives_one_profile_gives_them_all() {
    let newest = tempfile::tempdir().unwrap();
    let older = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    // The newest donor's host profile holds only a path package's unit.
    compiled_in(
        &newest.path().join("debug"),
        "local",
        "0123456789abcdef",
        "newest",
    );
    compiled_in(
        &newest.path().join("aarch64-apple-darwin/debug"),
        "arc-swap",
        "a6e3c4e34bae865c",
        "newest",
    );
    compiled_in(
        &older.path().join("debug"),
        "rustversion",
        "4c54d45ad42a6835",
        "older",
    );

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &arc_swap_and_rustversion(),
        &[
            donor_named(newest.path(), "newest"),
            donor_named(older.path(), "older"),
        ],
    );

    assert_eq!(outcome.donor, Some(PathBuf::from("/checkouts/newest")));
    assert_eq!(compiled_by(to.path(), ARC_SWAP).as_deref(), Some("newest"));
    assert_eq!(
        compiled_by(to.path(), RUSTVERSION),
        None,
        "rustversion came from a checkout other than the one arc-swap was compiled in"
    );
}

/// A target profile is not seeded beside a host profile this checkout built:
/// its proc macros are this checkout's own, with this checkout's crate
/// hashes, and older than the copies would be.
#[test]
fn no_profile_is_seeded_beside_one_this_checkout_built() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    compiled_in(
        &from.path().join("debug"),
        "rustversion",
        "4c54d45ad42a6835",
        "donor",
    );
    compiled_in(
        &from.path().join("aarch64-apple-darwin/debug"),
        "arc-swap",
        "a6e3c4e34bae865c",
        "donor",
    );
    compiled_in(
        &to.path().join("debug"),
        "rustversion",
        "4c54d45ad42a6835",
        "here",
    );

    let outcome = seed(
        to.path(),
        &[
            PathBuf::from("debug"),
            Path::new("aarch64-apple-darwin").join("debug"),
        ],
        &arc_swap_and_rustversion(),
        &[donor(from.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
    assert_eq!(compiled_by(to.path(), RUSTVERSION).as_deref(), Some("here"));
    assert!(!to.path().join("aarch64-apple-darwin/debug/build").exists());
}
#[test]
fn the_pinned_build_script_binary_comes_along() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");
    let pinned = profile.join(".mbx-build-script-shims/identity/mbx");
    std::fs::create_dir_all(pinned.parent().unwrap()).unwrap();
    std::fs::write(&pinned, b"mbx").unwrap();

    seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(
        std::fs::read(to.path().join("debug/.mbx-build-script-shims/identity/mbx")).unwrap(),
        b"mbx"
    );
}

#[cfg(unix)]
#[test]
fn a_failed_shim_copy_never_publishes_fresh_units() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");
    let shims = profile.join(".mbx-build-script-shims");
    std::fs::create_dir_all(&shims).unwrap();
    std::os::unix::fs::symlink("../missing", shims.join("unavailable")).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
    assert!(
        !to.path().join("debug/build").exists(),
        "Cargo must not see fresh units before their build-script shims"
    );

    std::fs::remove_file(shims.join("unavailable")).unwrap();
    std::fs::create_dir_all(shims.join("identity")).unwrap();
    std::fs::write(shims.join("identity/mbx"), b"mbx").unwrap();
    let retried = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );
    assert_eq!(
        retried.units, 1,
        "a later build can retry the complete copy"
    );
    assert!(
        to.path()
            .join("debug/.mbx-build-script-shims/identity/mbx")
            .is_file()
    );
}

#[test]
fn existing_pins_survive_resuming_a_profile_seed() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");
    let shims = profile.join(".mbx-build-script-shims");
    std::fs::create_dir_all(shims.join("donor")).unwrap();
    std::fs::write(shims.join("donor/mbx"), b"donor").unwrap();
    let destination = to.path().join("debug/.mbx-build-script-shims");
    std::fs::create_dir_all(destination.join("existing")).unwrap();
    std::fs::write(destination.join("existing/mbx"), b"existing").unwrap();
    #[cfg(unix)]
    std::fs::create_dir_all(destination.join("donor")).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert_eq!(
        std::fs::read(destination.join("donor/mbx")).unwrap(),
        b"donor"
    );
    assert_eq!(
        std::fs::read(destination.join("existing/mbx")).unwrap(),
        b"existing"
    );
}

#[test]
fn an_incomplete_source_pin_is_skipped_for_a_complete_donor() {
    let incomplete = tempfile::tempdir().unwrap();
    let complete = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    for source in [incomplete.path(), complete.path()] {
        let profile = source.join("debug");
        unit(&profile, "serde", "0123456789abcdef");
        std::fs::create_dir_all(profile.join(".mbx-build-script-shims/identity")).unwrap();
    }
    std::fs::write(
        complete
            .path()
            .join("debug/.mbx-build-script-shims/identity/mbx"),
        b"mbx",
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(incomplete.path()), donor(complete.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/.mbx-build-script-shims/identity/mbx")
            .is_file()
    );
}

#[cfg(unix)]
#[test]
fn a_donor_with_a_missing_launcher_pin_cannot_spread_broken_units() {
    // Both launchers install_launcher writes: the relative shell one, and the
    // direct shebang one naming the pin by absolute path.
    let launchers: [fn(&Path) -> String; 2] = [
        |_| {
            "#!/bin/sh\nMBX_BUILD_SCRIPT_SHIM_PATH=\"$0\" exec \"$(dirname \"$0\")/../../../../.mbx-build-script-shims/missing/mbx\" \"$@\"\n".to_string()
        },
        |profile| {
            format!(
                "#!{}/.mbx-build-script-shims/missing/mbx\n",
                profile.display()
            )
        },
    ];
    for launcher in launchers {
        let from = tempfile::tempdir().unwrap();
        let to = tempfile::tempdir().unwrap();
        let profile = from.path().join("debug");
        let compiled = unit(&profile, "serde", "0123456789abcdef");
        std::fs::write(compiled.join("out/build_script_build"), launcher(&profile)).unwrap();
        std::fs::write(compiled.join("out/build_script_build.mbx-real"), b"script").unwrap();
        let unrelated = profile.join(".mbx-build-script-shims/unrelated");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(unrelated.join("mbx"), b"unrelated").unwrap();

        let outcome = seed(
            to.path(),
            &[PathBuf::from("debug")],
            &registry(),
            &[donor(from.path())],
        );

        assert_eq!(outcome, SeedOutcome::default());
        assert!(!to.path().join("debug/build").exists());
    }
}

#[cfg(unix)]
#[test]
fn a_donor_whose_direct_launcher_names_its_pin_seeds_a_launcher_naming_ours() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let compiled = unit(&profile, "serde", "0123456789abcdef");
    let pinned = profile.join(".mbx-build-script-shims/identity/mbx");
    std::fs::create_dir_all(pinned.parent().unwrap()).unwrap();
    std::fs::write(&pinned, b"mbx").unwrap();
    std::fs::write(
        compiled.join("out/build_script_build"),
        format!("#!{}\n", pinned.display()),
    )
    .unwrap();
    std::fs::write(compiled.join("out/build_script_build.mbx-real"), b"script").unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    let launcher = std::fs::read_to_string(
        to.path()
            .join("debug/build/serde/0123456789abcdef/out/build_script_build"),
    )
    .unwrap();
    assert_eq!(
        crate::build_script::launcher_pin(&launcher),
        Some("identity/mbx")
    );
    assert!(
        !launcher.contains(&from.path().display().to_string()),
        "{launcher}"
    );
}

#[test]
fn only_units_the_donors_last_build_read_are_copied() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    if !crate::target_units::access_times_tracked(from.path()) {
        return;
    }
    let profile = from.path().join("debug");
    unit(&profile, "serde", "0123456789abcdef");
    let stale = unit(&profile, "serde", "fedcba9876543210");
    let old = SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60);
    for entry in std::fs::read_dir(stale.join("fingerprint"))
        .unwrap()
        .flatten()
    {
        std::fs::File::options()
            .write(true)
            .open(entry.path())
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(old)
                    .set_modified(old),
            )
            .unwrap();
    }
    // Windows opens a directory only with backup semantics, and setting its
    // times needs attribute access that a plain open does not ask for.
    #[cfg(windows)]
    let fingerprint = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(stale.join("fingerprint"))
            .unwrap()
    };
    #[cfg(not(windows))]
    let fingerprint = std::fs::File::open(stale.join("fingerprint")).unwrap();
    fingerprint.set_modified(old).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
    assert!(
        !to.path()
            .join("debug/build/serde/fedcba9876543210")
            .exists()
    );
}

#[test]
fn only_cargo_1_100_and_later_keep_units_in_directories() {
    assert!(keeps_units_in_directories(
        "cargo 1.100.0-nightly (98a09e7e7 2026-09-16)\n"
    ));
    assert!(keeps_units_in_directories("cargo 1.101.2 (abc 2027-01-01)"));
    assert!(keeps_units_in_directories("cargo 2.0.0"));
    assert!(!keeps_units_in_directories(
        "cargo 1.99.0-beta.7 (5f94df478 2026-08-27)"
    ));
    assert!(!keeps_units_in_directories(
        "cargo 1.98.1 (797e8a9bc 2026-08-05)"
    ));
    assert!(!keeps_units_in_directories("not cargo"));
    assert!(!keeps_units_in_directories(""));
}

#[test]
fn a_donor_with_nothing_usable_falls_through_to_the_next() {
    let unrelated = tempfile::tempdir().unwrap();
    let matching = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&unrelated.path().join("debug"), "tokio", "0123456789abcdef");
    unit(&matching.path().join("debug"), "serde", "0123456789abcdef");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(unrelated.path()), donor(matching.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
    assert!(!to.path().join("debug/build/tokio").exists());
}

#[test]
fn recency_follows_the_profiles_own_latest_build() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    // A later build of another profile or project claimed the donor since.
    let mut later = donor(from.path());
    later.updated_secs += 10 * 24 * 60 * 60;

    let outcome = seed(to.path(), &[PathBuf::from("debug")], &registry(), &[later]);

    assert_eq!(outcome.units, 1);
}

#[test]
fn a_target_triple_the_donor_built_is_seeded_too() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    // Chosen by `build.target` or `--target host-tuple`, so the arguments
    // never name it.
    let triple = Path::new("aarch64-unknown-linux-gnu").join("debug");
    unit(&from.path().join(&triple), "serde", "fedcba9876543210");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 2);
    assert!(
        to.path()
            .join(&triple)
            .join("build/serde/fedcba9876543210")
            .is_dir()
    );
}

#[test]
fn a_lane_is_seeded_from_the_same_lane_in_the_donor() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    unit(
        &from.path().join("check/debug"),
        "serde",
        "fedcba9876543210",
    );

    let outcome = super::seed(
        to.path(),
        Path::new("check"),
        &[PathBuf::from("debug")],
        &registry(),
        &triples(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("check/debug/build/serde/fedcba9876543210")
            .is_dir()
    );
    assert!(
        !to.path().join("debug").exists(),
        "a lane's build should leave the build profiles alone"
    );
}

/// A build's profiles are its lane's: the check lane below the managed target
/// is neither seeded with them nor, once built, a reason to leave them unseeded.
#[test]
fn a_build_seeds_its_own_lane_beside_a_built_check_lane() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    unit(
        &from.path().join("check/debug"),
        "serde",
        "fedcba9876543210",
    );
    unit(&to.path().join("check/debug"), "serde", "fedcba9876543210");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
}

#[cfg(unix)]
#[test]
fn symbolic_links_are_recreated_pointing_into_the_copy() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let source = unit(&from.path().join("debug"), "serde", "0123456789abcdef");
    std::fs::write(source.join("out/generated.rs"), b"generated").unwrap();
    std::os::unix::fs::symlink(
        source.join("out/generated.rs"),
        source.join("out/absolute.rs"),
    )
    .unwrap();
    std::os::unix::fs::symlink("generated.rs", source.join("out/relative.rs")).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde/0123456789abcdef");
    assert_eq!(
        std::fs::read_link(copied.join("out/absolute.rs")).unwrap(),
        copied.join("out/generated.rs"),
        "a link into the unit should point into this checkout's copy"
    );
    assert_eq!(
        std::fs::read_link(copied.join("out/relative.rs")).unwrap(),
        Path::new("generated.rs")
    );
    assert_eq!(
        std::fs::read(copied.join("out/absolute.rs")).unwrap(),
        b"generated"
    );
}

/// Give `unit` a build script's recorded run: `OUT_DIR` and its stdout.
fn run_output(unit: &Path, out_dir: &Path, stdout: &str) {
    std::fs::create_dir_all(unit.join("run")).unwrap();
    std::fs::write(
        unit.join("run/root-output"),
        out_dir.to_string_lossy().as_bytes(),
    )
    .unwrap();
    std::fs::write(unit.join("run/stdout"), stdout).unwrap();
}

#[test]
fn build_script_output_may_name_only_its_own_out_dir() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let own = unit(&profile, "serde", "0123456789abcdef");
    run_output(
        &own,
        &own.join("out"),
        &format!(
            "cargo:rustc-link-search=native={}\n",
            own.join("out").display()
        ),
    );
    let foreign = unit(&profile, "serde", "fedcba9876543210");
    run_output(
        &foreign,
        &foreign.join("out"),
        &format!(
            "cargo:rustc-link-search=native={}\n",
            profile.join("build/other/0000000000000000/out").display()
        ),
    );

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde");
    assert!(
        copied.join("0123456789abcdef").is_dir(),
        "Cargo rewrites the recorded OUT_DIR itself"
    );
    assert!(
        !copied.join("fedcba9876543210").exists(),
        "any other path into the donor would keep pointing there"
    );
}

#[test]
fn a_build_script_file_naming_the_donor_keeps_the_unit_out() {
    // Cargo rewrites the recorded OUT_DIR only in the stdout it replays. A
    // file the script left, such as CMake's cache, keeps naming the donor.
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let clean = unit(&profile, "serde", "0123456789abcdef");
    run_output(&clean, &clean.join("out"), "cargo:rerun-if-changed=x\n");
    std::fs::write(clean.join("out/note.txt"), "names no checkout").unwrap();
    let naming = unit(&profile, "serde", "fedcba9876543210");
    run_output(&naming, &naming.join("out"), "cargo:rerun-if-changed=x\n");
    std::fs::create_dir(naming.join("out/build")).unwrap();
    std::fs::write(
        naming.join("out/build/CMakeCache.txt"),
        format!("BUILD_DIR:PATH={}/out/build\n", naming.display()),
    )
    .unwrap();
    // A compiler unit has no recorded run, and its outputs are not scanned.
    let compiled = unit(&profile, "serde", "aaaaaaaaaaaaaaaa");
    std::fs::write(
        compiled.join("out/x.d"),
        format!("{}: src/lib.rs\n", compiled.display()),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome.units, 2);
    let copied = to.path().join("debug/build/serde");
    assert!(copied.join("0123456789abcdef").is_dir());
    assert!(copied.join("aaaaaaaaaaaaaaaa").is_dir());
    assert!(
        !copied.join("fedcba9876543210").exists(),
        "a copied CMakeCache.txt would make the script fail in this checkout"
    );
}

#[cfg(unix)]
#[test]
fn a_link_elsewhere_into_the_donor_keeps_the_unit_out() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = from.path().join("debug");
    let source = unit(&profile, "serde", "0123456789abcdef");
    let sibling = unit(&profile, "tokio", "fedcba9876543210");
    std::os::unix::fs::symlink(
        sibling.join("out/libx.rlib"),
        source.join("out/shared.rlib"),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(from.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
    assert!(
        !to.path().join("debug/build").exists(),
        "a unit that could not be copied leaves nothing that looks built"
    );
}

#[cfg(unix)]
#[test]
fn a_donor_whose_units_all_fail_to_copy_does_not_block_the_next() {
    let failing = tempfile::tempdir().unwrap();
    let working = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = failing.path().join("debug");
    let source = unit(&profile, "serde", "0123456789abcdef");
    std::os::unix::fs::symlink(profile.join("elsewhere"), source.join("out/escape")).unwrap();
    unit(&working.path().join("debug"), "serde", "fedcba9876543210");

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(failing.path()), donor(working.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/fedcba9876543210")
            .is_dir()
    );
    assert!(
        std::fs::read_dir(to.path().join("debug"))
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().contains(STAGING_SUFFIX)),
        "nothing staged is left behind"
    );
}

/// A donor whose checkout reaches its managed directory through `target`.
fn linked_donor(view: &Path, checkout: &Path) -> Donor {
    Donor {
        directory: view.to_path_buf(),
        workspace_root: checkout.to_path_buf(),
        updated_secs: donor(view).updated_secs,
    }
}

#[test]
fn paths_spelled_through_the_donors_target_link_are_checked_too() {
    let view = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    let linked = checkout.path().join("target/debug");
    // Cargo records these through `<checkout>/target`, not the managed path.
    let own = unit(&profile, "serde", "0123456789abcdef");
    let own_out = linked.join("build/serde/0123456789abcdef/out");
    run_output(
        &own,
        &own_out,
        &format!("cargo:rustc-link-search=native={}\n", own_out.display()),
    );
    let foreign = unit(&profile, "serde", "fedcba9876543210");
    run_output(
        &foreign,
        &linked.join("build/serde/fedcba9876543210/out"),
        &format!(
            "cargo:rustc-link-search=native={}\n",
            linked.join("build/other/0000000000000000/out").display()
        ),
    );

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[linked_donor(view.path(), checkout.path())],
    );

    assert_eq!(outcome.units, 1);
    assert!(
        to.path()
            .join("debug/build/serde/0123456789abcdef")
            .is_dir()
    );
    assert!(
        !to.path()
            .join("debug/build/serde/fedcba9876543210")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn links_spelled_through_the_donors_target_link_are_handled() {
    let view = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    let linked = checkout.path().join("target/debug");
    let inside = unit(&profile, "serde", "0123456789abcdef");
    std::os::unix::fs::symlink(
        linked.join("build/serde/0123456789abcdef/out/x.d"),
        inside.join("out/alias.d"),
    )
    .unwrap();
    let escaping = unit(&profile, "serde", "fedcba9876543210");
    std::os::unix::fs::symlink(
        linked.join("build/tokio/0000000000000000/out/libx.rlib"),
        escaping.join("out/shared.rlib"),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[linked_donor(view.path(), checkout.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde/0123456789abcdef");
    assert_eq!(
        std::fs::read_link(copied.join("out/alias.d")).unwrap(),
        copied.join("out/x.d"),
        "a link into the unit through the checkout's target link points into the copy"
    );
    assert!(
        !to.path()
            .join("debug/build/serde/fedcba9876543210")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn a_relative_link_out_of_its_unit_keeps_the_unit_out() {
    let view = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    let inside = unit(&profile, "serde", "0123456789abcdef");
    std::os::unix::fs::symlink("x.d", inside.join("out/alias.d")).unwrap();
    let escaping = unit(&profile, "serde", "fedcba9876543210");
    // Resolves to a sibling unit here; from the copy it would resolve into
    // whatever sits at the same place relative to this checkout.
    std::os::unix::fs::symlink(
        "../../../tokio/0000000000000000/out/libx.rlib",
        escaping.join("out/shared.rlib"),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(view.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde/0123456789abcdef");
    assert_eq!(
        std::fs::read_link(copied.join("out/alias.d")).unwrap(),
        Path::new("x.d")
    );
    assert!(
        !to.path()
            .join("debug/build/serde/fedcba9876543210")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn a_link_through_dot_dot_keeps_the_unit_out() {
    let view = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    // Harmless by name, but `out/` could itself be a link that `..` climbs
    // back out of somewhere else.
    let roundabout = unit(&profile, "serde", "0123456789abcdef");
    std::os::unix::fs::symlink(
        roundabout.join("out/../out/x.d"),
        roundabout.join("out/alias.d"),
    )
    .unwrap();
    let escaping = unit(&profile, "serde", "fedcba9876543210");
    std::os::unix::fs::symlink(
        escaping.join("out/../../../tokio/0000000000000000/out/libx.rlib"),
        escaping.join("out/shared.rlib"),
    )
    .unwrap();
    let plain = unit(&profile, "serde", "1111111111111111");
    std::os::unix::fs::symlink(plain.join("out/x.d"), plain.join("out/alias.d")).unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(view.path())],
    );

    assert_eq!(outcome.units, 1);
    let copied = to.path().join("debug/build/serde/1111111111111111");
    assert_eq!(
        std::fs::read_link(copied.join("out/alias.d")).unwrap(),
        copied.join("out/x.d")
    );
}

#[cfg(unix)]
#[test]
fn a_relative_link_that_climbs_out_and_back_keeps_the_unit_out() {
    let view = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let profile = view.path().join("debug");
    let source = unit(&profile, "serde", "0123456789abcdef");
    // Leaves the unit by `..` and names the donor's own unit on the way back
    // down: the same file here, but the donor's copy from any other checkout.
    let view_name = view.path().file_name().unwrap().to_str().unwrap();
    std::os::unix::fs::symlink(
        format!("../../../../../../{view_name}/debug/build/serde/0123456789abcdef/out/x.d"),
        source.join("out/roundabout.d"),
    )
    .unwrap();

    let outcome = seed(
        to.path(),
        &[PathBuf::from("debug")],
        &registry(),
        &[donor(view.path())],
    );

    assert_eq!(outcome, SeedOutcome::default());
}

#[test]
fn a_donor_path_deep_in_a_large_output_file_is_found() {
    let directory = tempfile::tempdir().unwrap();
    let mut contents = vec![b'x'; 3 * 1024 * 1024];
    // Straddle a read boundary so a path split across two chunks is caught.
    let at = 64 * 1024 - 5;
    contents.splice(at..at, b"/donor/checkout/target".iter().copied());
    std::fs::write(directory.path().join("big.bin"), contents).unwrap();

    let found = donor_path_in_files(directory.path(), &["/donor/checkout/target".to_string()]);

    assert_eq!(found.as_deref(), Some("/donor/checkout/target"));
}

#[test]
fn a_donor_path_spelled_with_forward_slashes_is_found() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("cache.txt"),
        "DIR=C:/work/donor/target/debug\n",
    )
    .unwrap();

    let found = donor_path_in_files(directory.path(), &[r"C:\work\donor\target".to_string()]);

    assert!(found.is_some());
}

#[test]
fn output_past_the_scan_budget_keeps_the_unit_out() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("huge.bin");
    let handle = std::fs::File::create(&file).unwrap();
    handle.set_len(SCAN_BUDGET + 1).unwrap();

    let found = donor_path_in_files(directory.path(), &["/donor".to_string()]);

    assert!(found.is_some_and(|reason| reason.contains("scan budget")));
}

#[test]
fn a_donor_path_in_stdout_spelled_with_forward_slashes_is_found() {
    let from = tempfile::tempdir().unwrap();
    let unit = from.path().join("unit");
    std::fs::create_dir_all(unit.join("run")).unwrap();
    std::fs::write(
        unit.join("run/stdout"),
        "cargo:rustc-link-search=C:/work/donor/target/x\n",
    )
    .unwrap();
    let donor = Donor {
        directory: PathBuf::from(r"C:\work\donor\target"),
        workspace_root: PathBuf::from(r"C:\work\donor"),
        ..donor(from.path())
    };

    assert!(foreign_path_in_output(&unit, &donor).is_some());
}
