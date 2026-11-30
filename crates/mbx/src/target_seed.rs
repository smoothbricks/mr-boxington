//! Registry build units copied into a profile a checkout has not built yet.
//!
//! A new checkout's first build asks the cache for every unit, which means
//! Cargo starts the mbx shim once per unit, and each one keys its inputs and
//! restores its outputs. From Cargo 1.100 a unit is one directory,
//! `<profile>/build/<package>/<hash>/`, holding its outputs, its fingerprint,
//! and a build script's run output. A registry or git package's unit hash and
//! fingerprint are the same in every checkout on a machine, so its directory
//! copied from another checkout's target directory is fresh in Cargo's eyes,
//! and Cargo skips the unit without starting rustc or the shim.
//!
//! The copy keeps what Cargo's freshness check depends on:
//!
//! - Only registry and git packages are copied. A path package's fingerprint
//!   trusts the modification times of its sources, so a unit copied from a
//!   checkout with different sources could pass as fresh.
//! - Modification times are copied, because Cargo rebuilds a unit whose
//!   dependency's outputs are newer than its own.
//! - Files are copied, which is a reflink where the filesystem supports one.
//!   Only read-only files are hard-linked: those are cache objects nothing
//!   writes in place. Fingerprints, build-script output, and `OUT_DIR` contents
//!   are rewritten in place by later builds, and sharing them would let one
//!   checkout's build change another's.
//! - Each unit is copied beside its final name and renamed into place, so an
//!   interrupted copy never leaves a fingerprint without its outputs.
//! - A build's profiles, the host's and each target triple's, all come from
//!   one checkout, and only into a checkout that has built none of them.
//!   rustc names a crate's dependencies by crate hash, which two checkouts can
//!   give the same unit differently, and a target's units read the host
//!   profile's proc macros. See [`seed`].
//! - Only the packages the build can read are copied: the lockfile's
//!   dependency closure of the packages it names with `-p`. Every unit is many
//!   files, and no build is waiting on the rest; a later build of other
//!   packages restores those from the cache.
//! - The donor's Cargo locks are never taken, so a seed never holds up a build
//!   in the other checkout. A unit is published only if nothing in it changed
//!   while it was copied. See [`copy_unit`].
//!
//! A unit copied from the other checkout that this build does not use is
//! removed later by [`crate::target_units`] like any other unused unit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Where each unit is copied before it is renamed into place.
const STAGING_SUFFIX: &str = ".mbx-seeding-";
/// How long before the most recent read in a donor's profile a unit may have
/// been read and still count as used by that profile's latest build.
/// `relatime` refreshes access times daily.
const RECENT_USE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SeedOutcome {
    pub units: u64,
    /// The checkout the units came from, when any did.
    pub donor: Option<PathBuf>,
}

/// A target directory units may be copied from.
#[derive(Debug, Clone)]
pub(crate) struct Donor {
    pub directory: PathBuf,
    pub workspace_root: PathBuf,
    /// When a build last claimed the directory, in seconds since the epoch.
    /// Donors are tried most recent first.
    pub updated_secs: u64,
}

impl Donor {
    /// Every path that reaches the donor's files. Cargo writes through the
    /// checkout's `target` link, so paths it records spell the target
    /// directory as `<checkout>/target` rather than the managed directory,
    /// and the checkout itself may be named by a build script too.
    fn spellings(&self) -> [&Path; 2] {
        [self.directory.as_path(), self.workspace_root.as_path()]
    }

    /// `path`, inside the donor's managed directory, and the same place
    /// spelled through the checkout's `target` link.
    #[cfg(unix)]
    fn respellings(&self, path: &Path) -> Vec<PathBuf> {
        let mut spellings = vec![path.to_path_buf()];
        if let Ok(inside) = path.strip_prefix(&self.directory) {
            spellings.push(self.workspace_root.join("target").join(inside));
        }
        spellings
    }
}

/// Whether `cargo -V` output names Cargo 1.100 or later, the first release
/// that keeps each unit in a directory of its own.
pub(crate) fn keeps_units_in_directories(version: &str) -> bool {
    let Some(number) = version.split_whitespace().nth(1) else {
        return false;
    };
    let mut parts = number.split(['.', '-']);
    match (
        parts.next().and_then(|part| part.parse::<u64>().ok()),
        parts.next().and_then(|part| part.parse::<u64>().ok()),
    ) {
        (Some(major), Some(minor)) => major > 1 || (major == 1 && minor >= 100),
        _ => false,
    }
}

/// The profile directories, relative to the target directory, a Cargo
/// command writes: the host profile, and the same profile below each
/// `--target` it names.
pub(crate) fn profile_directories(arguments: &[String]) -> Vec<PathBuf> {
    let profile = match crate::managed_linker::cargo_profile(arguments).as_str() {
        "dev" | "test" => "debug".to_owned(),
        "bench" => "release".to_owned(),
        other => other.to_owned(),
    };
    let mut directories = vec![PathBuf::from(&profile)];
    for target in crate::managed_linker::cargo_targets(arguments) {
        // A target given as a JSON file builds under the file's stem.
        if let Some(stem) = Path::new(target.trim()).file_stem() {
            directories.push(Path::new(stem).join(&profile));
        }
    }
    directories
}

/// The packages a Cargo command names with `-p` or `--package`, or `None` when
/// it names none, builds the whole workspace, or names one by a pattern.
pub(crate) fn cargo_packages(arguments: &[String]) -> Option<BTreeSet<String>> {
    let mut packages = BTreeSet::new();
    let mut arguments = arguments
        .iter()
        .take_while(|argument| argument.as_str() != "--");
    while let Some(argument) = arguments.next() {
        let spec = match argument.as_str() {
            "--workspace" | "--all" => return None,
            "-p" | "--package" => arguments.next()?.as_str(),
            other => match other
                .strip_prefix("--package=")
                .or_else(|| other.strip_prefix("-p"))
            {
                Some(spec) => spec,
                None => continue,
            },
        };
        packages.insert(package_name(spec)?);
    }
    (!packages.is_empty()).then_some(packages)
}

/// The name in a Cargo package spec: `name`, `name@1.0`, `name:1.0`, or a URL
/// ending `#name@1.0`. `None` for a pattern or a URL without a name, either of
/// which can mean several packages.
fn package_name(spec: &str) -> Option<String> {
    let spec = spec.rsplit('#').next().unwrap_or(spec);
    if spec.contains('/') {
        return None;
    }
    let name = spec.split(['@', ':']).next().unwrap_or(spec).trim();
    (!name.is_empty() && !name.contains(['*', '?', '['])).then(|| name.to_owned())
}

/// The registry and git packages a build of `roots` can read: those with a
/// `source` in the lockfile's dependency closure of `roots`, less any name a
/// path package also uses. Every one in the lockfile when `roots` is `None`
/// or names a package the lockfile does not hold.
pub(crate) fn registry_packages(
    lockfile: &str,
    roots: Option<&BTreeSet<String>>,
) -> BTreeSet<String> {
    let Ok(lock) = lockfile.parse::<toml::Table>() else {
        return BTreeSet::new();
    };
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    fn name(package: &toml::Value) -> Option<&str> {
        package.get("name").and_then(toml::Value::as_str)
    }
    let path = packages
        .iter()
        .filter(|package| package.get("source").is_none())
        .filter_map(name)
        .collect::<BTreeSet<_>>();
    let reached = roots
        .and_then(|roots| dependency_closure(packages, roots))
        .unwrap_or_else(|| (0..packages.len()).collect());
    reached
        .into_iter()
        .map(|index| &packages[index])
        .filter(|package| package.get("source").is_some())
        .filter_map(name)
        .filter(|name| !path.contains(name))
        .map(str::to_owned)
        .collect()
}

/// The lockfile packages `roots` reach, by index, themselves included, along
/// every dependency the lockfile records: normal, build and dev, for every
/// platform. `None` when a root is not in the lockfile.
fn dependency_closure(
    packages: &[toml::Value],
    roots: &BTreeSet<String>,
) -> Option<BTreeSet<usize>> {
    let field = |index: usize, key: &str| packages[index].get(key).and_then(toml::Value::as_str);
    let mut by_name = BTreeMap::<&str, Vec<usize>>::new();
    for index in 0..packages.len() {
        if let Some(name) = field(index, "name") {
            by_name.entry(name).or_default().push(index);
        }
    }
    let mut pending = Vec::new();
    for root in roots {
        pending.extend(by_name.get(root.as_str())?.iter().copied());
    }
    let mut reached = BTreeSet::new();
    while let Some(index) = pending.pop() {
        if !reached.insert(index) {
            continue;
        }
        let dependencies = packages[index]
            .get("dependencies")
            .and_then(toml::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for dependency in dependencies.iter().filter_map(toml::Value::as_str) {
            // `name`, `name version` or `name version (source)`: the version
            // is written only when the lockfile holds the name more than once.
            let mut words = dependency.split_whitespace();
            let Some(name) = words.next() else {
                continue;
            };
            let version = words.next();
            let candidates = by_name.get(name).map(Vec::as_slice).unwrap_or_default();
            pending.extend(candidates.iter().copied().filter(|&candidate| {
                version.is_none_or(|version| field(candidate, "version") == Some(version))
            }));
        }
    }
    Some(reached)
}

/// Copy `packages`' units into the profiles, relative to `lane` in `view`, of
/// a build that has built none of them. `lane` is empty for a build's own
/// profiles, or the directory a check lane or the editor writes below the
/// managed target, whose units come from the same directory in each donor.
/// `profiles` starts with the host profile; the same profile below any target
/// triple a donor has built, a directory named for one of `triples`, is seeded
/// too, since a target chosen by Cargo configuration or `host-tuple` never
/// appears as a directory name in the arguments. Any other directory there is
/// not this build's: a lane, or a target directory of its own that a
/// `--target-dir` below `target/` names.
///
/// Every profile comes from one donor: the first, most recent first, with
/// usable units. rustc names each dependency of a crate by the crate hash it
/// had in the build that compiled the crate, and two checkouts building the
/// same registry unit can give it different crate hashes, since a crate that
/// includes a file from its `OUT_DIR` hashes that file's path. A target's
/// units read the host profile's proc macros, so a target profile copied from
/// one checkout beside a host profile from another, or beside this checkout's
/// own, is fresh to Cargo and fails in rustc with E0463. A dependency Cargo
/// builds here instead is newer than the copies that read it, and Cargo
/// rebuilds those.
pub(crate) fn seed(
    view: &Path,
    lane: &Path,
    profiles: &[PathBuf],
    packages: &BTreeSet<String>,
    triples: &BTreeSet<String>,
    donors: &[Donor],
) -> SeedOutcome {
    let Some(host) = profiles.first() else {
        return SeedOutcome::default();
    };
    if packages.is_empty() {
        return SeedOutcome::default();
    }
    let destination = view.join(lane);
    let built = || {
        profiles
            .iter()
            .cloned()
            .chain(lane_profiles(view, lane, host, triples))
            .any(|profile| destination.join(profile).join("build").exists())
    };
    if built() {
        return SeedOutcome::default();
    }
    for donor in donors {
        let source = donor.directory.join(lane);
        let candidates = profiles
            .iter()
            .cloned()
            .chain(lane_profiles(&donor.directory, lane, host, triples))
            .filter(|profile| has_units(&source.join(profile).join("build")))
            .collect::<BTreeSet<_>>();
        if candidates.is_empty() {
            continue;
        }
        match seed_profiles(donor, &source, &destination, &candidates, packages, built) {
            Ok(Copied::Units(0)) => {}
            Ok(Copied::Units(units)) => {
                return SeedOutcome {
                    units,
                    donor: Some(donor.workspace_root.clone()),
                };
            }
            Ok(Copied::Built) => return SeedOutcome::default(),
            Err(error) => log::debug!(
                "could not copy build units from {}: {error}",
                source.display()
            ),
        }
    }
    SeedOutcome::default()
}

/// `host`, and the same profile below each directory of `lane` in `root` that
/// names a target in `triples`.
fn lane_profiles(
    root: &Path,
    lane: &Path,
    host: &Path,
    triples: &BTreeSet<String>,
) -> Vec<PathBuf> {
    let mut profiles = vec![host.to_path_buf()];
    profiles.extend(
        subdirectories(&root.join(lane))
            .into_iter()
            .filter_map(|directory| directory.file_name()?.to_str().map(str::to_owned))
            .filter(|name| triples.contains(name))
            .map(|triple| Path::new(&triple).join(host)),
    );
    profiles
}

/// What seeding a build's profiles from one donor came to.
enum Copied {
    /// Units copied; none means the donor had nothing usable, and the next
    /// donor is worth trying.
    Units(u64),
    /// A build in this checkout holds one of the profiles, or started one
    /// first, so nothing may be seeded beside it.
    Built,
}

/// Whether `build` holds any Cargo 1.100 unit, `<package>/<hash>/fingerprint`.
fn has_units(build: &Path) -> bool {
    subdirectories(build).iter().any(|package| {
        subdirectories(package)
            .iter()
            .any(|unit| unit.join("fingerprint").is_dir())
    })
}

/// Copy `profiles`' units from one donor, holding this checkout's Cargo lock of
/// each of them first, so no build here starts one meanwhile. The donor's locks
/// are left alone: a seed can take minutes on a busy disk, and a build in the
/// donor would wait on it all that time. [`copy_unit`] publishes only the
/// units that did not change while they were copied.
fn seed_profiles(
    donor: &Donor,
    source: &Path,
    destination: &Path,
    profiles: &BTreeSet<PathBuf>,
    packages: &BTreeSet<String>,
    built: impl Fn() -> bool,
) -> std::io::Result<Copied> {
    let mut locks = Vec::with_capacity(profiles.len());
    for profile in profiles {
        let into = destination.join(profile);
        std::fs::create_dir_all(&into)?;
        let Some(lock) = try_lock(&into.join(".cargo-lock"))? else {
            return Ok(Copied::Built);
        };
        locks.push(lock);
    }
    // A build that got a lock first may have started one of the profiles.
    if built() {
        return Ok(Copied::Built);
    }
    // A published unit can already be fresh to Cargo after an interrupted
    // seed, so every profile's launcher dependencies come first. Nothing is
    // copied yet if one fails, and the next donor is free to give them all.
    for profile in profiles {
        copy_build_script_shims(donor, &source.join(profile), &destination.join(profile))?;
    }
    let mut units = 0;
    for profile in profiles {
        let into = destination.join(profile);
        remove_abandoned_staging(&into);
        units += copy_units(donor, &source.join(profile), &into, packages);
    }
    Ok(Copied::Units(units))
}

/// Copy one profile's units, which the caller holds this checkout's Cargo lock of.
fn copy_units(
    donor: &Donor,
    source: &Path,
    destination: &Path,
    packages: &BTreeSet<String>,
) -> u64 {
    // Only the units this profile's latest build read, when access times say
    // which those are: the ones read within a day of its most recent read. A
    // build of another profile or project in the donor does not move this.
    // Without access times every unit of the package is copied, and the ones
    // this checkout does not use are collected later.
    let used_since = if crate::target_units::access_times_tracked(source) {
        subdirectories(&source.join("build"))
            .iter()
            .flat_map(|package| subdirectories(package))
            .map(|unit| unit.join("fingerprint"))
            .filter(|fingerprint| fingerprint.is_dir())
            .map(|fingerprint| crate::target_units::last_use(&fingerprint))
            .max()
            .and_then(|latest| latest.checked_sub(RECENT_USE))
    } else {
        None
    };
    let mut units = 0;
    for package in subdirectories(&source.join("build")) {
        let Some(name) = package.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !packages.contains(name) {
            continue;
        }
        for unit in subdirectories(&package) {
            let fingerprint = unit.join("fingerprint");
            if !fingerprint.is_dir()
                || used_since
                    .is_some_and(|since| crate::target_units::last_use(&fingerprint) < since)
            {
                continue;
            }
            let Some(hash) = unit.file_name() else {
                continue;
            };
            match copy_unit(&unit, destination, name, hash, donor) {
                Ok(()) => units += 1,
                Err(error) => log::debug!("did not copy {}: {error}", unit.display()),
            }
        }
    }
    units
}

/// Publish pinned identities individually, so a seed can resume or merge
/// with existing pins without exposing a partial binary.
fn copy_build_script_shims(
    donor: &Donor,
    source: &Path,
    destination: &Path,
) -> std::io::Result<()> {
    let shims = source.join(".mbx-build-script-shims");
    let entries = match std::fs::read_dir(&shims) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let shims_destination = destination.join(".mbx-build-script-shims");
    std::fs::create_dir_all(&shims_destination)?;
    let links = Links {
        source: &shims,
        destination: &shims_destination,
        donor,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let pinned = shims_destination.join(&name);
        if pinned.join("mbx").is_file() {
            continue;
        }
        if !entry.path().join("mbx").is_file() {
            return Err(std::io::Error::other(format!(
                "build-script pin {} has no mbx binary",
                entry.path().display()
            )));
        }
        let staging = destination.join(format!(
            ".mbx-build-script-shims-{}{STAGING_SUFFIX}{}",
            name.to_string_lossy(),
            std::process::id()
        ));
        let copied = copy_tree(&entry.path(), &staging, &links, &mut Vec::new())
            .and_then(|()| std::fs::rename(&staging, &pinned));
        if copied.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        copied?;
    }
    Ok(())
}

fn try_lock(path: &Path) -> std::io::Result<Option<fslock::LockFile>> {
    let mut lock = fslock::LockFile::open(path)?;
    Ok(lock.try_lock()?.then_some(lock))
}

/// Copy `unit` to `build/<package>/<hash>` in `profile` by way of a staging
/// directory beside the profile's `build/`. Nothing is created under `build/`
/// until the unit is complete, since a `build/` directory is what tells the
/// next donor this profile has been built.
///
/// No lock keeps the donor's Cargo from rebuilding the unit meanwhile, so the
/// copy is published only if it is of one build. Cargo empties a unit's
/// fingerprint before it rebuilds the unit, and rustc gives every output it
/// writes a new modification time: a unit whose fingerprint reads the same
/// after the copy as before, and whose other files kept their sizes and times,
/// was not rebuilt while it was copied. Fingerprint files are compared by
/// content, since `-Zmtime-on-use` moves the time of one on every build that
/// uses the unit. The checks of the unit's contents read the copy, so what
/// they pass is what is published.
fn copy_unit(
    unit: &Path,
    profile: &Path,
    package: &str,
    hash: &std::ffi::OsStr,
    donor: &Donor,
) -> std::io::Result<()> {
    let fingerprint = unit.join("fingerprint");
    let before = file_contents(&fingerprint)?;
    let final_path = profile.join("build").join(package).join(hash);
    let staging = profile.join(format!(
        ".{package}-{}{STAGING_SUFFIX}{}",
        hash.to_string_lossy(),
        std::process::id()
    ));
    let links = Links {
        source: unit,
        destination: &final_path,
        donor,
    };
    let mut read = Vec::new();
    let copied = copy_tree(unit, &staging, &links, &mut read).and_then(|()| {
        if file_contents(&fingerprint)? != before || !unchanged(&read, &fingerprint) {
            return Err(std::io::Error::other(
                "Cargo rebuilt it while it was copied",
            ));
        }
        #[cfg(unix)]
        validate_build_script_pins(&staging, &donor_pins(unit)?)?;
        if let Some(path) = foreign_path_in_output(&staging, donor) {
            return Err(std::io::Error::other(format!(
                "its build-script output names {path}"
            )));
        }
        #[cfg(unix)]
        // The unit ends up at `build/<package>/<hash>` below the profile.
        retarget_launchers(&staging, profile, 3)?;
        std::fs::create_dir_all(profile.join("build").join(package))?;
        std::fs::rename(&staging, &final_path)
    });
    if copied.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    copied
}

/// The name and content of every file directly in `directory`, by name.
fn file_contents(directory: &Path) -> std::io::Result<Vec<(std::ffi::OsString, Vec<u8>)>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push((entry.file_name(), std::fs::read(entry.path())?));
        }
    }
    files.sort_unstable();
    Ok(files)
}

/// Whether every file a copy read, other than those below `except`, still has
/// the size and modification time it had then.
fn unchanged(read: &[Read], except: &Path) -> bool {
    read.iter()
        .filter(|file| !file.path.starts_with(except))
        .all(|file| {
            std::fs::symlink_metadata(&file.path).is_ok_and(|metadata| {
                metadata.len() == file.len
                    && metadata
                        .modified()
                        .is_ok_and(|modified| modified == file.modified)
            })
        })
}

/// The pins of the profile that holds `unit`, `build/<package>/<hash>` below it.
#[cfg(unix)]
fn donor_pins(unit: &Path) -> std::io::Result<PathBuf> {
    unit.ancestors()
        .nth(3)
        .map(|profile| profile.join(".mbx-build-script-shims"))
        .ok_or_else(|| std::io::Error::other("build-script unit has no Cargo profile directory"))
}

/// The file in a profile directory that records where its profile was when
/// the launchers were last written, so a moved target directory is noticed.
#[cfg(unix)]
pub(crate) const LAUNCHER_ROOT_MARKER: &str = ".mbx-launcher-root";

/// Repair the launchers of every profile below `root`, whether it sits there
/// directly (`debug`) or below a target triple (`<triple>/debug`). Profiles are
/// found on disk rather than from the command line, since Cargo configuration
/// can choose a target the arguments never name. Only a profile in `wanted`,
/// relative to `root` and written by this build, is waited for. Another may be
/// held by a Cargo that is waiting on this very build, as when a build script
/// starts a build in the same workspace, so it is repaired only if it is free.
#[cfg(unix)]
pub(crate) fn repair_all_launchers(root: &Path, wanted: &[PathBuf]) {
    let has_shims = |directory: &Path| directory.join(".mbx-build-script-shims").is_dir();
    let repair = |profile: &Path| {
        let wait = profile
            .strip_prefix(root)
            .is_ok_and(|relative| wanted.iter().any(|wanted| wanted == relative));
        repair_launchers(profile, wait);
    };
    for child in subdirectories(root) {
        if has_shims(&child) {
            repair(&child);
        }
        for grandchild in subdirectories(&child) {
            if has_shims(&grandchild) {
                repair(&grandchild);
            }
        }
    }
}

/// Where a profile is, spelled the same however it was reached: the checkout's
/// `target` link and the managed directory it points at name one directory.
#[cfg(unix)]
pub(crate) fn launcher_root(profile: &Path) -> Option<Vec<u8>> {
    let resolved = std::fs::canonicalize(profile)
        .or_else(|_| std::path::absolute(profile))
        .ok()?;
    Some(resolved.as_os_str().as_encoded_bytes().to_vec())
}

/// Repair the build-script launchers of a profile whose target directory has
/// moved since they were written, since each names the pinned mbx by absolute
/// path and Cargo reruns a script without compiling it again. Costs one small
/// read for a profile that has not moved.
#[cfg(unix)]
pub(crate) fn repair_launchers(profile: &Path, wait: bool) {
    let shims = profile.join(".mbx-build-script-shims");
    let Some(current) = launcher_root(profile) else {
        return;
    };
    let current = current.as_slice();
    let marker = profile.join(LAUNCHER_ROOT_MARKER);
    if !shims.is_dir() || std::fs::read(&marker).is_ok_and(|recorded| recorded == current) {
        return;
    }
    // Cargo holds this lock while it builds, and `install` replaces launchers
    // with freshly compiled scripts under it. Rewriting launchers without it
    // could overwrite a script another build has just compiled. Wait for it,
    // as Cargo would: this build is about to wait for the same lock, and runs
    // a launcher that still names the old path as soon as it has it. The lock
    // is released on return, before Cargo asks for it.
    let Ok(mut lock) = fslock::LockFile::open(&profile.join(".cargo-lock")) else {
        return;
    };
    let locked = if wait {
        lock.lock().is_ok()
    } else {
        lock.try_lock().unwrap_or(false)
    };
    if !locked {
        return;
    }
    if std::fs::read(&marker).is_ok_and(|recorded| recorded == current) {
        return;
    }
    match retarget_launchers(&profile.join("build"), profile, 1) {
        Ok(()) => {
            let _ = std::fs::write(&marker, current);
        }
        Err(error) => log::debug!(
            "could not repair the build-script launchers in {}: {error}",
            profile.display()
        ),
    }
}

/// Point the build-script launchers in a copied unit at the mbx pinned in the
/// receiving profile, since a launcher names it by absolute path.
#[cfg(unix)]
fn retarget_launchers(directory: &Path, profile: &Path, depth: usize) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            retarget_launchers(&path, profile, depth + 1)?;
        } else if kind.is_file()
            && entry.file_name().to_str().is_some_and(|name| {
                (name.starts_with("build-script-") || name.starts_with("build_script_"))
                    && !name.ends_with(crate::session::BUILD_SCRIPT_REAL_SUFFIX)
            })
        {
            crate::build_script::retarget_launcher(&path, profile, depth + 1)?;
        }
    }
    Ok(())
}

/// An older interrupted seed may already have left a donor's launcher
/// without its pin. Do not copy that damage into another fresh unit. `pins`
/// is the donor profile's, which either launcher form names.
#[cfg(unix)]
fn validate_build_script_pins(unit: &Path, pins: &Path) -> std::io::Result<()> {
    let out = unit.join("out");
    let entries = match std::fs::read_dir(&out) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("build_script_") && !name.starts_with("build-script-") {
            continue;
        }
        let executable = entry.path();
        if !crate::session::build_script_real_path(&executable).is_file() {
            continue;
        }
        let launcher = std::fs::read_to_string(&executable)?;
        let pinned = crate::build_script::launcher_pin(&launcher)
            .map(|pin| pins.join(pin))
            .ok_or_else(|| std::io::Error::other("unrecognized build-script launcher"))?;
        if !pinned.is_file() {
            return Err(std::io::Error::other(format!(
                "build-script launcher {} names missing pin {}",
                executable.display(),
                pinned.display()
            )));
        }
    }
    Ok(())
}

/// A path into the donor's target directory in a build script's recorded
/// output, other than its own `OUT_DIR`.
///
/// Cargo rewrites the `OUT_DIR` it recorded in `run/root-output` to the new
/// one when it replays `run/stdout`, so `cargo:rustc-link-search` into the
/// script's own output follows the copy. Any other path into the donor would
/// keep pointing there, and the copied unit would depend on another checkout.
fn foreign_path_in_output(unit: &Path, donor: &Donor) -> Option<String> {
    let stdout = std::fs::read(unit.join("run/stdout")).ok()?;
    let stdout = String::from_utf8_lossy(&stdout);
    let out_dir = std::fs::read_to_string(unit.join("run/root-output")).unwrap_or_default();
    let remaining = if out_dir.trim().is_empty() {
        stdout.into_owned()
    } else {
        stdout.replace(out_dir.trim(), "")
    };
    let spellings = donor
        .spellings()
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    // Tools such as CMake write a path with forward slashes on Windows, so the
    // stdout check looks for that spelling too.
    let remaining_slashes = remaining.replace('\\', "/");
    spellings
        .iter()
        .find(|path| {
            remaining.contains(path.as_str())
                || remaining_slashes.contains(path.replace('\\', "/").as_str())
        })
        .cloned()
        .or_else(|| donor_path_in_files(&unit.join("out"), &spellings))
}

/// The most bytes read from one unit's output files while looking for a donor
/// path. A unit that holds more than this is left unseeded, since seeding must
/// stay quick and nothing can say the rest is clean.
const SCAN_BUDGET: u64 = 64 * 1024 * 1024;

/// How much of a file is read at a time.
const SCAN_CHUNK: usize = 64 * 1024;

/// A donor path named by a file a build script left in its `OUT_DIR`.
///
/// Cargo rewrites `OUT_DIR` only in the stdout it replays, so a file such as
/// CMake's cache that records `OUT_DIR/build` keeps naming the donor, and the
/// script fails in the checkout that received the copy. Files are read in
/// chunks, so a large one is checked without being held in memory. Links are
/// not followed. A file or directory that cannot be read, or output past the
/// scan budget, keeps the unit out, since nothing can say it is clean.
fn donor_path_in_files(directory: &Path, spellings: &[String]) -> Option<String> {
    // A path may be written with either separator, so look for both.
    let mut needles: Vec<String> = Vec::new();
    for spelling in spellings {
        for needle in [spelling.clone(), spelling.replace('\\', "/")] {
            if !needles.contains(&needle) {
                needles.push(needle);
            }
        }
    }
    let mut budget = SCAN_BUDGET;
    scan_directory(directory, &needles, &mut budget)
}

fn scan_directory(directory: &Path, needles: &[String], budget: &mut u64) -> Option<String> {
    let unreadable = || Some(format!("{} (unreadable)", directory.display()));
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return unreadable(),
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return unreadable();
        };
        let Ok(kind) = entry.file_type() else {
            return unreadable();
        };
        if kind.is_dir() {
            if let Some(found) = scan_directory(&entry.path(), needles, budget) {
                return Some(found);
            }
        } else if kind.is_file()
            && let Some(found) = scan_file(&entry.path(), needles, budget)
        {
            return Some(found);
        }
    }
    None
}

fn scan_file(path: &Path, needles: &[String], budget: &mut u64) -> Option<String> {
    use std::io::Read;
    let unreadable = || Some(format!("{} (unreadable)", path.display()));
    let Ok(mut file) = std::fs::File::open(path) else {
        return unreadable();
    };
    let longest = needles.iter().map(String::len).max().unwrap_or(0);
    let mut window: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; SCAN_CHUNK];
    loop {
        let read = match file.read(&mut chunk) {
            Ok(0) => return None,
            Ok(read) => read,
            Err(_) => return unreadable(),
        };
        let Some(left) = budget.checked_sub(read as u64) else {
            return Some(format!("{} (past the scan budget)", path.display()));
        };
        *budget = left;
        window.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&window);
        if let Some(found) = needles.iter().find(|needle| text.contains(needle.as_str())) {
            return Some(found.clone());
        }
        // Keep the tail, so a path split across two chunks is still found.
        let keep = longest.saturating_sub(1).min(window.len());
        window.drain(..window.len() - keep);
    }
}

/// Finish removing staging directories an interrupted seeding left.
fn remove_abandoned_staging(profile: &Path) {
    let Ok(listing) = std::fs::read_dir(profile) else {
        return;
    };
    for entry in listing.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.contains(STAGING_SUFFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Where symbolic links in a copied tree may point.
// Only Unix copies symbolic links; Windows leaves such a unit for the build.
#[cfg_attr(not(unix), allow(dead_code))]
struct Links<'a> {
    /// The tree being copied.
    source: &'a Path,
    /// Where the copy will finally live.
    destination: &'a Path,
    donor: &'a Donor,
}

/// A file as a copy read it: its size and modification time then.
struct Read {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

/// Copy a directory tree, keeping every file's modification time and leaving
/// the source's access times as they were. Each file copied is added to
/// `read` as the copy found it.
fn copy_tree(
    source: &Path,
    destination: &Path,
    links: &Links,
    read: &mut Vec<Read>,
) -> std::io::Result<()> {
    std::fs::create_dir(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&from, &to, links, read)?;
        } else if kind.is_file() {
            let metadata = entry.metadata()?;
            copy_file(&from, &to, &metadata)?;
            read.push(Read {
                path: from,
                len: metadata.len(),
                modified: metadata.modified()?,
            });
        } else if kind.is_symlink() {
            copy_symlink(&from, &to, links)?;
        } else {
            return Err(std::io::Error::other(format!(
                "{} is neither a file, a directory, nor a link",
                from.display()
            )));
        }
    }
    Ok(())
}

/// Recreate a symbolic link, such as one a build script left in `OUT_DIR`.
///
/// A target with `..` in it is never copied: where `..` lands depends on
/// every link along the way, in this checkout as well as the donor, and no
/// reading of the name alone can say both agree. Without it the answer is
/// plain. A relative link can only lead deeper into the unit, whose shape the
/// copy reproduces, so it is kept. An absolute link into the unit points into
/// the copy instead. One to anywhere else in the donor checkout, including its
/// target directory through either spelling, would let this checkout read or
/// write the other's files, so the unit is not copied. Any other absolute
/// link is kept.
#[cfg(unix)]
fn copy_symlink(from: &Path, to: &Path, links: &Links) -> std::io::Result<()> {
    let target = std::fs::read_link(from)?;
    if target
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(std::io::Error::other(format!(
            "{} links through `..`",
            from.display()
        )));
    }
    if target.is_relative() {
        return std::os::unix::fs::symlink(target, to);
    }
    let inside = links
        .donor
        .respellings(links.source)
        .into_iter()
        .find_map(|source| target.strip_prefix(source).ok().map(Path::to_path_buf));
    let target = if let Some(inside) = inside {
        links.destination.join(inside)
    } else if links
        .donor
        .spellings()
        .iter()
        .any(|spelling| target.starts_with(spelling))
    {
        return Err(std::io::Error::other(format!(
            "{} links into the other checkout's target directory",
            from.display()
        )));
    } else {
        target
    };
    std::os::unix::fs::symlink(target, to)
}

/// Windows needs privileges to create a symbolic link, so a unit holding one
/// is left for the build to produce.
#[cfg(not(unix))]
fn copy_symlink(from: &Path, _to: &Path, _links: &Links) -> std::io::Result<()> {
    Err(std::io::Error::other(format!(
        "{} is a symbolic link",
        from.display()
    )))
}

fn copy_file(from: &Path, to: &Path, metadata: &std::fs::Metadata) -> std::io::Result<()> {
    if metadata.permissions().readonly() && std::fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    let modified = metadata.modified()?;
    let accessed = metadata.accessed().ok();
    // A reflink, as APFS makes, keeps both times and reads no data, so most
    // copies need neither time written: each write is a metadata transaction,
    // and a seed copies thousands of files. Reading the times back is cheaper.
    if let Some(accessed) = accessed
        && std::fs::metadata(from)
            .and_then(|now| now.accessed())
            .is_ok_and(|now| now != accessed)
    {
        // The copy read the source. Putting its access time back keeps this
        // copy from counting as a build using the donor's unit.
        let _ = std::fs::File::open(from)
            .and_then(|file| file.set_times(std::fs::FileTimes::new().set_accessed(accessed)));
    }
    let copied = std::fs::metadata(to)?;
    if copied.modified()? == modified
        && accessed.is_none_or(|accessed| copied.accessed().is_ok_and(|now| now == accessed))
    {
        return Ok(());
    }
    let mut times = std::fs::FileTimes::new().set_modified(modified);
    if let Some(accessed) = accessed {
        times = times.set_accessed(accessed);
    }
    // `copy` carries the mode, so a copied read-only file needs a handle that
    // does not ask for write access; an owner may set times through one on
    // Unix. Windows needs write access to change a file's times.
    let file = if metadata.permissions().readonly() {
        std::fs::File::open(to)?
    } else {
        std::fs::OpenOptions::new().write(true).open(to)?
    };
    file.set_times(times)
}

fn subdirectories(directory: &Path) -> Vec<PathBuf> {
    let Ok(listing) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    listing
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

#[cfg(test)]
#[path = "target_seed_tests.rs"]
mod tests;
