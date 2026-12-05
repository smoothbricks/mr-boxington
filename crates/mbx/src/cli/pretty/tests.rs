use super::*;
use model::{CacheMix, segments};

#[test]
fn segments_partition_exactly_and_handle_extremes() {
    for mix in [
        CacheMix::default(),
        CacheMix {
            hits: 7,
            misses: 2,
            bypasses: 1,
            saved_ns: 0,
            unconsulted: 0,
        },
        CacheMix {
            hits: u64::MAX,
            misses: u64::MAX,
            bypasses: u64::MAX,
            saved_ns: 0,
            unconsulted: 0,
        },
    ] {
        for width in 0..=80 {
            assert_eq!(segments(&mix, width).iter().sum::<usize>(), width);
        }
    }
    assert_eq!(
        segments(
            &CacheMix {
                hits: 7,
                misses: 2,
                bypasses: 1,
                saved_ns: 0,
                unconsulted: 0
            },
            20
        ),
        [14, 4, 2]
    );
}

#[test]
fn cache_mix_matches_existing_stats_and_excludes_probes() {
    let mut stats = AgentStats::default();
    stats.lookups = 10;
    stats.hits = 6;
    stats.verifications = 1;
    stats.compiler = BTreeMap::from([("miss".into(), mbx_cache_core::CompilerStats::new(3, 0))]);
    stats.bypasses = BTreeMap::from([("compiler-query".into(), 4), ("unsupported".into(), 2)]);
    stats.avoided_compiler_duration_ns = 42;
    let mix = CacheMix::from(stats);
    assert_eq!(
        (mix.hits, mix.misses, mix.bypasses, mix.saved_ns),
        (6, 3, 2, 42)
    );
}

#[test]
fn fresh_artifacts_are_not_cache_hits_and_missing_timings_stay_unknown() {
    let mut model = Model::new(&["build".into()]);
    assert!(model.cargo(r##"{"reason":"compiler-artifact","package_id":"registry+url#demo@1.0.0","target":{"name":"demo"},"fresh":true}"##));
    assert_eq!(model.fresh, 1);
    assert_eq!(model.mix.hits, 0);
    assert_eq!(model.done[0].duration, None);
    assert_eq!(model.units_total, None);
    assert!(model.status("    Building [======> ] 2/10: demo"));
    assert_eq!((model.units_done, model.units_total), (2, Some(10)));
}

#[test]
fn native_test_output_tracks_suites_and_failures_without_fabricated_times() {
    let mut model = Model::new(&["test".into()]);
    assert!(model.test_line("running 2 tests"));
    assert!(model.test_line("test good ... ok"));
    assert!(model.test_line("test bad ... FAILED"));
    model.test_line("failures:");
    assert!(!model.test_line("---- bad stdout ----"));
    model.test_line("panic at src/lib.rs:3:4");
    model.test_line("failures:");
    assert_eq!((model.tests_passed, model.tests_failed), (1, 1));
    assert!(model.failures[0].1.contains("panic at"));
    assert_eq!(model.done[0].duration, None);
    assert!(model.test_line("running 1 test"));
    assert_eq!((model.suite_done, model.suite_total), (0, 1));
    assert!(!model.test_line("custom harness output"));
}

/// On a terminal, libtest colours each result and resets with the terminal's
/// sgr0, which on xterm starts with a charset escape.
#[test]
fn coloured_test_results_count_as_they_arrive() {
    assert_eq!(strip_ansi("a\x1b(Bb\x1b=c\x1b[1;31md\x1b"), "abcd");
    let mut model = Model::new(&["test".into()]);
    assert!(model.test_line("running 2 tests"));
    for line in [
        "test a ... \x1b[31mFAILED\x1b(B\x1b[m",
        "test b ... \x1b[32mok\x1b(B\x1b[m",
    ] {
        assert!(model.test_line(&strip_ansi(line)), "{line:?}");
    }
    assert_eq!(
        (model.tests_failed, model.tests_passed, model.suite_done),
        (1, 1, 2)
    );
}

/// Check that display options leave application arguments untouched and that
/// toolchain selectors and placement configuration do not hide the Cargo verb.
#[test]
fn argument_injection_preserves_command_and_program_arguments() {
    const FORMAT: &str = "--message-format=json,json-diagnostic-rendered-ansi";
    let args = vec![
        "run".into(),
        "--bin=server".into(),
        "--".into(),
        "--message-format=custom".into(),
    ];
    assert_eq!(
        cargo_arguments(&args),
        [
            "run",
            "--message-format=json,json-diagnostic-rendered-ansi",
            "--bin=server",
            "--",
            "--message-format=custom"
        ]
    );
    // `cargo run` passes everything from the first positional argument on to
    // the program, with or without a `--`, so the flag must precede it.
    for (args, expected) in [
        (vec!["run", "tui"], vec!["run", FORMAT, "tui"]),
        (
            vec!["run", "--release", "tui", "--flag"],
            vec!["run", FORMAT, "--release", "tui", "--flag"],
        ),
        (
            vec!["run", "tui", "--", "--flag"],
            vec!["run", FORMAT, "tui", "--", "--flag"],
        ),
        (
            vec!["+stable", "r", "tui"],
            vec!["+stable", "r", FORMAT, "tui"],
        ),
    ] {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        assert!(eligible(&args), "{args:?}");
        assert_eq!(cargo_arguments(&args), expected, "{args:?}");
    }
    assert!(eligible(&args));
    let prefixed = vec!["+stable".into(), "test".into(), "--".into(), "works".into()];
    assert!(eligible(&prefixed));
    assert_eq!(cargo_verb(&prefixed), Some("test"));
    let placed = vec![
        "--config".into(),
        "build.target-dir='checkout/target'".into(),
        "test".into(),
    ];
    // Eligibility is checked before mbx adds its own placement config, but
    // the renderer still needs the verb from the final Cargo arguments.
    assert_eq!(cargo_verb(&placed), Some("test"));
    assert_eq!(
        cargo_arguments(&prefixed),
        [
            "+stable",
            "test",
            "--message-format=json,json-diagnostic-rendered-ansi",
            "--",
            "works"
        ]
    );
    for args in [
        vec!["test", "--message-format=json"],
        vec!["build", "-q"],
        vec!["check", "--config=foo"],
        vec!["metadata"],
    ] {
        assert!(!eligible(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        ));
    }
}

#[test]
fn seeding_replaces_the_builders_base_environment_with_the_process_environment() {
    let mut command = CommandBuilder::new("cargo");
    // Stand-ins for what portable-pty reads from the Windows registry.
    command.env("PATH", "registry-path");
    command.env("OS", "Windows_NT");
    command.env("REMOVED_BY_SHELL", "registry-value");

    seed_process_environment(
        &mut command,
        [
            ("PATH".into(), "process-only;registry-path".into()),
            ("OS".into(), "mbx-process-only-os".into()),
        ],
    );
    command.env("CARGO_TERM_PROGRESS_WHEN", "always");

    assert_eq!(
        command.get_env("PATH"),
        Some(OsStr::new("process-only;registry-path"))
    );
    assert_eq!(
        command.get_env("OS"),
        Some(OsStr::new("mbx-process-only-os"))
    );
    assert_eq!(command.get_env("REMOVED_BY_SHELL"), None);
    assert_eq!(
        command.get_env("CARGO_TERM_PROGRESS_WHEN"),
        Some(OsStr::new("always"))
    );
}

/// Runs `command` in a PTY and returns what it printed up to its `done` line.
fn output_through_pty(command: CommandBuilder) -> String {
    let pair = NativePtySystem::default()
        .openpty(PtySize {
            rows: 24,
            cols: 500,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut input = pair.master.take_writer().unwrap();
    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        const QUERY: &[u8] = b"\x1b[6n";
        let mut bytes = [0; 4096];
        // The query can straddle two reads, so keep the last few bytes.
        let mut seen = Vec::new();
        while let Ok(n @ 1..) = reader.read(&mut bytes) {
            // ConPTY asks for the cursor position and emits nothing more until
            // the host answers.
            seen.extend_from_slice(&bytes[..n]);
            if seen.windows(QUERY.len()).any(|window| window == QUERY) {
                let _ = input.write_all(b"\x1b[1;1R").and_then(|()| input.flush());
            }
            seen.drain(..seen.len().saturating_sub(QUERY.len() - 1));
            if send.send(bytes[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut output = Vec::new();
    while !String::from_utf8_lossy(&output).contains("\ndone") {
        match receive.recv_timeout(Duration::from_secs(30)) {
            Ok(chunk) => output.extend(chunk),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    String::from_utf8_lossy(&output).into_owned()
}

#[test]
fn pty_child_inherits_the_seeded_environment_not_the_registry() {
    let probe = "mbxprobe-process-only";
    // `OS` and `TEMP` are registry-backed on Windows: override one, remove the
    // other, and prepend to `PATH`, as a calling shell might.
    let process: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(key, _)| !key.eq_ignore_ascii_case("TEMP") && !key.eq_ignore_ascii_case("OS"))
        .map(|(key, value)| {
            if key.eq_ignore_ascii_case("PATH") {
                let paths = std::env::split_paths(&value);
                let joined = std::env::join_paths(
                    std::iter::once(std::path::PathBuf::from(probe)).chain(paths),
                );
                (key, joined.unwrap())
            } else {
                (key, value)
            }
        })
        .chain([("OS".into(), "mbx-process-only-os".into())])
        .collect();

    #[cfg(windows)]
    let (mut command, unset) = {
        let mut command = CommandBuilder::new("cmd");
        command.args([
            "/d",
            "/c",
            "echo path=%PATH%& echo os=%OS%& echo temp=%TEMP%& echo done",
        ]);
        (command, "temp=%TEMP%")
    };
    #[cfg(not(windows))]
    let (mut command, unset) = {
        let mut command = CommandBuilder::new("sh");
        command.args([
            "-c",
            "echo path=$PATH; echo os=$OS; echo temp=${TEMP-unset}; echo done",
        ]);
        (command, "temp=unset")
    };
    seed_process_environment(&mut command, process);

    let output = output_through_pty(command);
    assert!(output.contains(&format!("path={probe}")), "{output}");
    assert!(output.contains("os=mbx-process-only-os"), "{output}");
    assert!(output.contains(unset), "{output}");
}

#[cfg(unix)]
#[test]
fn preserves_signalled_exit_status() {
    use std::os::unix::process::ExitStatusExt;
    let status = portable_pty::ExitStatus::from(std::process::ExitStatus::from_raw(libc::SIGTERM));
    assert_eq!(status_code(&status), 143);
}

#[test]
fn presentation_keeps_reserved_rows_and_clips_diagnostics() {
    let mut model = Model::new(&["build".into()]);
    let empty = view::render(&mut model, None, 80, 27);
    assert_eq!(empty.size().1, 27);
    assert!(strip_ansi(&empty.to_string()).contains("total unknown"));
    assert!(model.status("   Compiling a-crate v0.1.0 (/tmp/a-crate)"));
    assert!(model.cargo(r##"{"reason":"compiler-artifact","package_id":"path+file:///tmp/a-crate#0.1.0","target":{"name":"a_crate"},"fresh":false}"##));
    assert!(model.live.is_empty());
    assert!(model.done[0].duration.is_some());
    let populated = view::render(&mut model, None, 80, 27);
    assert_eq!(populated.size().1, 27);
    model.warnings.push(model::Warning {
        message: "warning".into(),
        rendered: "wide 文本\n".repeat(100),
        location: None,
        help: None,
    });
    let mut browser = view::Browser {
        inspecting: true,
        scroll: usize::MAX,
        selected: 0,
    };
    let block = view::render(&mut model, Some(&mut browser), 20, 12);
    assert!(block.size().0 <= 20);
    assert_eq!(block.size().1, 12);
    assert!(browser.scroll < 200);
}

#[test]
fn terse_and_ignored_test_summaries_remain_accurate() {
    let mut model = Model::new(&["test".into()]);
    model.test_line("running 3 tests");
    model.test_line("..i");
    model.test_line("test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s");
    assert_eq!(
        (
            model.tests_passed,
            model.tests_failed,
            model.tests_ignored,
            model.suite_done
        ),
        (2, 0, 1, 3)
    );
}

#[test]
fn failed_build_does_not_fill_unfinished_units() {
    let mut model = Model::new(&["build".into()]);
    model.units_total = Some(10);
    model.units_done = 3;
    model.build_finished = true;
    model.build_ok = Some(false);
    let text = strip_ansi(&view::render(&mut model, None, 110, 30).to_string());
    assert!(text.contains("3/10 units"));
    assert!(text.contains(&"░".repeat(20)));
    model.units_total = None;
    model.build_ok = Some(true);
    let text = strip_ansi(&view::render(&mut model, None, 110, 30).to_string());
    assert!(text.contains("total unknown"));
}

#[test]
fn status_words_in_child_output_are_preserved() {
    let mut model = Model::new(&["build".into()]);
    for line in [
        "Compiling assets",
        "Checking configuration",
        "   Compiling assets",
        "    Checking configuration",
        "Finished generating assets",
        "Building [assets] 1/2: images",
    ] {
        assert!(!model.status(line), "consumed child output: {line}");
    }
    assert!(model.live.is_empty());
    assert!(model.status("   Compiling demo v1.2.3 (/tmp/demo)"));
    assert!(model.status("    Checking demo v1.2.3"));
    assert!(model.status("    Finished `dev` profile [unoptimized] target(s) in 0.2s"));
}

#[test]
fn final_summary_keeps_only_its_content_rows() {
    let mut model = Model::new(&["build".into()]);
    model.finished = Some((true, Duration::from_secs(2)));
    let block = view::render(&mut model, None, 80, 27);
    assert_eq!(block.size().1, view::summary(&model).size().1);
    assert!(block.size().1 < 10);
}

#[test]
fn passing_test_stdout_does_not_open_failure_browser() {
    let mut model = Model::new(&["test".into()]);
    for line in [
        "running 1 test",
        "test works ... ok",
        "successes:",
        "---- works stdout ----",
        "hello",
        "test result: ok. 1 passed; 0 failed; 0 ignored;",
    ] {
        model.test_line(line);
    }
    assert!(model.failures.is_empty());
    for line in [
        "running 1 test",
        "test fails ... FAILED",
        "failures:",
        "---- fails stdout ----",
        "panic detail",
    ] {
        model.test_line(line);
    }
    assert_eq!(model.failures.len(), 1);
    assert!(model.failures[0].1.contains("panic detail"));
}

#[test]
fn active_rows_keep_slots_and_cache_outcomes_remain_explicit() {
    let mut model = Model::new(&["build".into()]);
    model.status("   Compiling zeta v1.0.0");
    model.status("   Compiling alpha v1.0.0");
    let original = model.slots.clone();
    assert!(model.cargo(r#"{"reason":"compiler-artifact","package_id":"path+file:///zeta#zeta@1.0.0","target":{"name":"zeta"},"filenames":["/tmp/libzeta-1111111111111111.rmeta"],"fresh":false}"#));
    assert_eq!(model.slots[1], original[1]);
    let mut stats = AgentStats::default();
    stats
        .unit_outcomes
        .insert("zeta:1111111111111111".into(), ["hit".into()].into());
    model.update_stats(stats.clone());
    assert!(strip_ansi(&view::render(&mut model, None, 110, 27).to_string()).contains("hit"));
    stats
        .unit_outcomes
        .get_mut("zeta:1111111111111111")
        .unwrap()
        .insert("miss".into());
    model.update_stats(stats);
    assert!(strip_ansi(&view::render(&mut model, None, 110, 27).to_string()).contains("mixed"));
}

#[test]
fn malformed_versions_and_large_exit_codes_stay_failures_or_passthrough() {
    let mut model = Model::new(&["build".into()]);
    assert!(!model.status("   Compiling assets v1.2.not-a-version"));
    assert_eq!(
        status_code(&portable_pty::ExitStatus::with_exit_code(256)),
        1
    );
}

#[test]
fn small_viewports_promote_waiting_crates_without_moving_visible_crates() {
    let mut model = Model::new(&["build".into()]);
    for name in ["first", "second", "third", "fourth", "fifth", "sixth"] {
        model.status(&format!("   Compiling {name} v1.0.0"));
    }
    view::render(&mut model, None, 80, 14);
    assert_eq!(model.slots.len(), 1);
    assert!(model.cargo(r#"{"reason":"compiler-artifact","package_id":"path+file:///first#first@1.0.0","target":{"name":"first"},"fresh":false}"#));
    assert_eq!(model.slots[0].as_deref(), Some("second v1.0.0"));
    let text = strip_ansi(&view::render(&mut model, None, 80, 14).to_string());
    assert!(text.contains("second"));
    view::render(&mut model, None, 80, 24);
    assert_eq!(model.slots[0].as_deref(), Some("second v1.0.0"));
    assert_eq!(model.slots.len(), 6);
}

#[test]
fn a_long_build_is_summarized_in_minutes_rather_than_hundreds_of_seconds() {
    let mut model = Model::new(&["build".into()]);
    model.finished = Some((true, std::time::Duration::from_secs(813)));
    model.mix.saved_ns = 6_600_000_000_000;
    let text = strip_ansi(&view::summary(&model).to_string());
    assert!(text.contains("Built in 13m 33s"), "{text}");
    assert!(text.contains("saved ~1h 50m compiler work"), "{text}");
}

#[test]
fn summary_uses_the_cargo_verb_and_build_scripts_normalize_like_rustc() {
    for (arguments, expected) in [
        (vec!["c".into()], "Checked"),
        (vec!["+stable".into(), "check".into()], "Checked"),
        (
            vec!["build".into(), "--features".into(), "unchecked".into()],
            "Built",
        ),
    ] {
        let model = Model::new(&arguments);
        assert!(strip_ansi(&view::summary(&model).to_string()).contains(expected));
    }
    let mut model = Model::new(&["build".into()]);
    model.cargo(r#"{"reason":"compiler-artifact","package_id":"path+file:///demo#demo@1.0.0","target":{"name":"build-script-build","kind":["custom-build"]},"filenames":["/tmp/demo-1111111111111111/build-script-build"],"fresh":false}"#);
    assert_eq!(
        model.done[0].cache_target.as_deref(),
        Some("build_script_build:1111111111111111")
    );
}

#[test]
fn cargo_fingerprints_isolate_versions_and_match_compiler_arguments() {
    let mut model = Model::new(&["build".into()]);
    for (version, hash) in [("1.0.0", "1111111111111111"), ("2.0.0", "2222222222222222")] {
        model.cargo(&serde_json::json!({"reason":"compiler-artifact", "package_id":format!("serde@{version}"), "target":{"name":"serde"}, "filenames":[format!("/tmp/libserde-{hash}.rmeta")], "fresh":false}).to_string());
    }
    assert_ne!(model.done[0].cache_target, model.done[1].cache_target);
    assert_eq!(
        model.done[0].cache_target,
        crate::session::compiler_unit_key(
            "serde",
            ["-C".into(), "extra-filename=-1111111111111111".into()]
        )
    );
    assert!(
        crate::session::compiler_unit_key("serde", ["--crate-name".into(), "serde".into()])
            .is_none()
    );
}

#[test]
fn uplifted_artifacts_match_shim_outcomes_without_merging_packages_or_tests() {
    use std::path::Path;
    for (name, kind, filename) in [
        ("my-app", "bin", "/tmp/target/debug/my-app"),
        ("foo", "lib", "/tmp/target/debug/libfoo.rlib"),
        ("foo", "cdylib", "/tmp/target/debug/libfoo.dylib"),
    ] {
        let mut model = Model::new(&["build".into()]);
        let manifest = "/tmp/project/Cargo.toml";
        let message = serde_json::json!({
            "reason":"compiler-artifact", "package_id":"project@1.0.0",
            "manifest_path":manifest, "target":{"name":name,"crate_types":[kind]},
            "profile":{"test":false}, "filenames":[filename], "fresh":false
        });
        model.cargo(&message.to_string());
        let arguments = vec![
            "--crate-type".into(),
            kind.into(),
            "--out-dir=/tmp/target/debug/deps".into(),
            "-Cextra-filename=-1111111111111111".into(),
        ];
        let shim = crate::session::compiler_uplifted_unit_key(
            &name.replace('-', "_"),
            Path::new(manifest),
            &arguments,
        )
        .unwrap();
        assert_eq!(model.done[0].cache_target.as_deref(), Some(shim.as_str()));
        assert_ne!(
            Some(shim.clone()),
            crate::session::compiler_uplifted_unit_key(
                name,
                Path::new("/tmp/other-version/Cargo.toml"),
                &arguments,
            )
        );
        let mut test_arguments = arguments.clone();
        test_arguments.push("--test".into());
        assert!(
            crate::session::compiler_uplifted_unit_key(name, Path::new(manifest), &test_arguments,)
                .is_none()
        );
        model.outcomes.insert(shim, ["hit".into()].into());
        let text = strip_ansi(&view::render(&mut model, None, 80, 24).to_string());
        assert!(text.contains("hit"), "{text}");
    }
}

#[test]
fn mascot_keeps_progress_readable_and_leaves_successful_builds() {
    let mut model = Model::new(&["build".into()]);
    model.units_total = Some(100);
    model.units_done = 91;
    for width in [50, 80, 95, 96, 110] {
        let block = view::render(&mut model, None, width, 27);
        assert!(block.size().0 <= width);
        assert_eq!(block.size().1, 27);
        let text = strip_ansi(&block.to_string());
        // Only the mascot draws half blocks.
        assert_eq!(text.contains('▀'), width >= 96, "{text}");
        if width >= 80 {
            assert!(text.contains("91/100 units"), "{text}");
        }
    }
    // A compiler error shows the failure pose, and its monocle chain, before
    // Cargo reports the build.
    // Inspect styles directly: NO_COLOR can suppress ANSI in Display output.
    let chain = norimel::Color::Rgb(189, 125, 35);
    let has_chain = |block: norimel::Block| {
        block
            .runs()
            .any(|(_, _, _, style)| style.fg == chain || style.bg == chain)
    };
    assert!(!has_chain(view::render(&mut model, None, 110, 27)));
    model
        .errors
        .push("error[E0425]: cannot find value `x` in this scope".into());
    assert!(has_chain(view::render(&mut model, None, 110, 27)));
    // A failed build keeps the knocked-over box beside its summary.
    model.finished = Some((false, Duration::from_secs(1)));
    let failed = view::render(&mut model, None, 110, 27);
    assert_eq!(failed.size().1, 9);
    assert!(strip_ansi(&failed.to_string()).contains("Failed"));
    // Each mascot cell reaches the terminal with its own glyph, fg and bg.
    use crate::cli::mascot::{self, Pose};
    use norimel::Color;
    let paint =
        |color: Option<mascot::Rgb>| color.map_or(Color::Reset, |(r, g, b)| Color::Rgb(r, g, b));
    let mut painted = vec![Vec::new(); mascot::HEIGHT];
    let mascot_x = failed.size().0 - mascot::WIDTH as u16;
    for (x, y, text, style) in failed.runs() {
        for (i, glyph) in text.chars().enumerate() {
            if usize::from(x) + i >= usize::from(mascot_x) {
                painted[usize::from(y)].push((glyph, style.fg, style.bg));
            }
        }
    }
    let knocked = mascot::draw(Pose {
        failed: true,
        ..Pose::default()
    });
    let expected: Vec<Vec<_>> = knocked
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| (cell.glyph, paint(cell.fg), paint(cell.bg)))
                .collect()
        })
        .collect();
    assert_eq!(painted, expected);
    // A successful build leaves only its summary.
    model.errors.clear();
    model.finished = Some((true, Duration::from_secs(1)));
    let done = view::render(&mut model, None, 110, 27);
    let text = strip_ansi(&done.to_string());
    assert!(text.contains("Built"), "{text}");
    assert!(!text.contains('▀'), "{text}");
    assert_eq!(done.size().1, view::summary(&model).size().1);
}

/// Cargo's counts arrive in jumps: an incremental build's first progress line
/// is already 97/98, and a burst of cache hits finishes many units between two
/// frames. The drawn lid still comes down a pixel at a time and never rises,
/// including through the test phase, whose suite counts restart per binary.
#[test]
fn mascot_lid_descends_a_pixel_per_frame_through_jumps_in_progress() {
    use crate::cli::mascot::LID_MAX;
    let replay = |lines: &[&str]| {
        let mut model = Model::new(&["test".into()]);
        let mut lids = vec![model.lid_shown];
        let mut frame = |model: &mut Model| {
            view::render(model, None, 110, 27);
            lids.push(model.lid_shown);
        };
        frame(&mut model);
        for line in lines {
            // As the decoder routes lines: Cargo's until the build finishes.
            if model.build_finished || !(model.cargo(line) || model.status(line)) {
                model.test_line(line);
            }
            frame(&mut model);
            frame(&mut model);
        }
        lids
    };
    let finished = r#"{"reason":"build-finished","success":true}"#;
    for lines in [
        &[
            "    Building [=======================> ] 97/98: mbx(bin)",
            finished,
            "running 2 tests",
            "test first ... ok",
        ][..],
        &[
            "    Building [          ] 0/60",
            "    Building [          ] 3/60",
            "    Building [========> ] 58/60",
            "    Building [========> ] 59/60",
            finished,
        ],
        &[
            "    Building [   ] 0/3",
            "    Building [=> ] 3/3",
            finished,
            "running 0 tests",
        ],
    ] {
        let lids = replay(lines);
        assert_eq!(lids[0], LID_MAX);
        // Each render holds the lid or lowers it by one pixel.
        let steps = lids.windows(2).map(|pair| pair[0].checked_sub(pair[1]));
        assert!(
            steps.clone().all(|step| matches!(step, Some(0 | 1))),
            "{lids:?}"
        );
        let moves = steps.filter(|step| *step == Some(1)).count();
        assert_eq!(moves, usize::from(LID_MAX), "{lids:?}");
        assert_eq!(lids.last(), Some(&0), "{lids:?}");
    }
}

const ERASE: &str = "\r\x1b[2A\x1b[J";

fn drawn_frame() -> Frame {
    let mut frame = Frame::default();
    frame.draw(b"", "block\r\nrows\r\n".into(), 2);
    frame
}

#[test]
fn finished_lines_wait_and_reach_the_terminal_with_the_next_frame() {
    let mut frame = drawn_frame();
    // Small bursts wait until the next frame so the panel does not blink.
    assert!(frame.write(b"warning: one\r\n").is_empty());
    assert!(frame.write(b"warning: two\r\n").is_empty());
    assert_eq!(
        String::from_utf8(frame.draw(b"", "block\r\nrows\r\n".into(), 2)).unwrap(),
        format!("{ERASE}warning: one\r\nwarning: two\r\nblock\r\nrows\r\n")
    );
    assert_eq!(frame.drawn, 2);
}

#[test]
fn partial_lines_are_shown_at_once_and_keep_the_block_away() {
    let mut frame = drawn_frame();
    assert!(frame.write(b"held\r\n").is_empty());
    assert_eq!(
        String::from_utf8(frame.write(b"Password: ")).unwrap(),
        format!("{ERASE}held\r\nPassword: ")
    );
    assert_eq!(frame.drawn, 0);
}

#[test]
fn a_new_frame_carries_held_output_and_diagnostics_above_the_block() {
    let mut frame = drawn_frame();
    assert!(frame.write(b"line\r\n").is_empty());
    assert_eq!(
        String::from_utf8(frame.draw(b"note\n", "next\r\n".into(), 1)).unwrap(),
        format!("{ERASE}line\r\nnote\r\nnext\r\n")
    );
    assert_eq!(frame.drawn, 1);
}

#[test]
fn output_after_the_block_is_committed_passes_through_untouched() {
    let mut frame = drawn_frame();
    frame.commit();
    assert_eq!(frame.write(b"output\r\n"), b"output\r\n");
}

#[test]
fn a_crlf_split_across_chunks_is_written_together() {
    let mut frame = drawn_frame();
    // The PTY's CRLF reaches the decoder as `text\r` and then `\n`.
    assert!(frame.write(b"Finished\r").is_empty());
    assert!(frame.write(b"\n").is_empty());
    assert_eq!(
        String::from_utf8(frame.draw(b"", "block\r\nrows\r\n".into(), 2)).unwrap(),
        format!("{ERASE}Finished\r\nblock\r\nrows\r\n")
    );
}

#[test]
fn a_crlf_split_across_reads_keeps_the_block_until_the_lf_arrives() {
    let start = Instant::now();
    let mut frame = drawn_frame();
    assert!(frame.write(b"Finished\r").is_empty());
    // The read ended between CR and LF: the next frame waits for the LF.
    assert!(frame.awaiting_lf(start));
    assert_eq!(frame.drawn, 2);
    assert!(frame.write(b"\n").is_empty());
    assert!(!frame.awaiting_lf(start));
    assert_eq!(
        String::from_utf8(frame.draw(b"", "block\r\nrows\r\n".into(), 2)).unwrap(),
        format!("{ERASE}Finished\r\nblock\r\nrows\r\n")
    );
}

#[test]
fn a_bare_carriage_return_is_shown_above_the_next_frame_not_overwritten_by_it() {
    let mut frame = drawn_frame();
    assert!(frame.write(b"progress\r").is_empty());
    assert_eq!(
        String::from_utf8(frame.draw(b"", "next\r\n".into(), 1)).unwrap(),
        format!("{ERASE}progress\r\nnext\r\n")
    );
}

#[test]
fn only_output_ending_in_a_cr_makes_a_frame_wait() {
    let mut frame = drawn_frame();
    assert!(!frame.trailing_cr());
    frame.write(b"Finished\r");
    assert!(frame.trailing_cr());
    frame.write(b"\n");
    assert!(!frame.trailing_cr());
}

#[test]
fn the_lf_after_a_bare_cr_that_a_frame_already_ended_is_not_written_twice() {
    let mut frame = drawn_frame();
    assert!(frame.write(b"50%\r").is_empty());
    assert_eq!(
        String::from_utf8(frame.draw(b"", "next\r\n".into(), 1)).unwrap(),
        format!("{ERASE}50%\r\nnext\r\n")
    );
    // The child's LF arrives after the grace period, once the line has ended.
    assert!(frame.write(b"\n").is_empty());
    assert_eq!(
        String::from_utf8(frame.draw(b"", "next\r\n".into(), 1)).unwrap(),
        "\r\x1b[1A\x1b[Jnext\r\n",
        "no blank row"
    );
    // Only one LF is owed; the next is ordinary output.
    assert!(frame.write(b"\n").is_empty());
    assert_eq!(
        String::from_utf8(frame.draw(b"", "next\r\n".into(), 1)).unwrap(),
        "\r\x1b[1A\x1b[J\nnext\r\n"
    );
}

#[test]
fn clearing_the_block_ends_a_held_bare_cr_line() {
    let mut frame = drawn_frame();
    assert!(frame.write(b"progress\r").is_empty());
    assert_eq!(
        String::from_utf8(frame.clear()).unwrap(),
        format!("{ERASE}progress\r\n")
    );
    assert_eq!(frame.drawn, 0);
    assert!(frame.write(b"\n").is_empty(), "the LF is already owed");
}

#[test]
fn each_carriage_return_gets_its_own_grace_period() {
    let start = Instant::now();
    let mut frame = drawn_frame();
    assert!(!frame.awaiting_lf(start), "nothing held");
    assert!(frame.write(b"a\r").is_empty());
    assert!(frame.awaiting_lf(start));
    assert!(frame.awaiting_lf(start + CR_GRACE / 2));
    let expired = start + CR_GRACE;
    assert!(!frame.awaiting_lf(expired), "no LF came: draw the line");
    frame.draw(b"", "next\r\n".into(), 1);
    // A new CR after the flush must not inherit the expired timer.
    assert!(frame.write(b"b\r").is_empty());
    assert!(frame.awaiting_lf(expired + Duration::from_millis(1)));
    assert!(!frame.awaiting_lf(expired + Duration::from_millis(1) + CR_GRACE));
}

#[test]
fn cursor_query_is_answered_and_hidden_even_when_split_across_reads() {
    let mut query = CursorQuery::default();
    let mut input = Vec::new();
    let mut shown = Vec::new();
    for chunk in [&b"ab\x1b["[..], b"6ncd\x1b[6n\x1b"] {
        shown.extend(query.answer(chunk.to_vec(), &mut input).unwrap());
    }
    shown.extend(query.answer(b"[0m".to_vec(), &mut input).unwrap());
    // Only the startup request is answered; the later one reaches the terminal.
    assert_eq!(shown, b"abcd\x1b[6n\x1b[0m");
    assert_eq!(input, b"\x1b[1;1R");
}

#[test]
fn incomplete_cursor_query_at_end_of_output_is_returned() {
    let mut query = CursorQuery::default();
    let mut input = Vec::new();
    let shown = query.answer(b"done\x1b[6".to_vec(), &mut input).unwrap();
    assert_eq!(shown, b"done");
    assert_eq!(query.take(), b"\x1b[6");
    assert!(input.is_empty());
}

#[test]
fn block_height_stays_within_half_the_terminal() {
    assert_eq!(block_height(0), 1);
    assert_eq!(block_height(3), 1);
    // Short terminals keep the old size so the progress rows are not cropped.
    assert_eq!(block_height(16), 14);
    assert_eq!(block_height(24), 14);
    assert_eq!(block_height(30), 15);
    assert_eq!(block_height(42), 21);
    assert_eq!(block_height(200), 27);
}

#[test]
fn passed_through_harness_output_is_not_amplified_by_per_chunk_panel_redraws() {
    const LINES: usize = 100_000;
    const LINE: &[u8] = b"TRAILING_HARNESS_OUTPUT\n";
    // macOS/Unix PTYs typically deliver small (~1 KiB) chunks under load.
    const CHUNK_SIZE: usize = 1024;
    const STEP: Duration = Duration::from_micros(250);
    assert_eq!(LINE.len(), 24);

    let args = vec!["test".into(), "--test".into(), "custom".into()];
    let mut renderer = Renderer::new(&args, Screen::with_output(Vec::new()), 110, 36);
    let stats = AgentStats::default;
    let start = Instant::now();
    let mut now = start;

    // Populate a realistic completed-build panel (compiled rows + mascot) and
    // draw the initial live panel so we measure one panel's exact byte size.
    for artifact in [
        r#"{"reason":"compiler-artifact","package_id":"path+file:///tmp/dep#dep@0.1.0","target":{"name":"dep"},"fresh":false}"#,
        r#"{"reason":"compiler-artifact","package_id":"path+file:///tmp/app#pretty-check@0.1.0","target":{"name":"pretty_check"},"fresh":false}"#,
        r#"{"reason":"compiler-artifact","package_id":"path+file:///tmp/app#pretty-check@0.1.0","target":{"name":"pretty-check"},"fresh":false}"#,
        r#"{"reason":"compiler-artifact","package_id":"path+file:///tmp/app#pretty-check@0.1.0","target":{"name":"custom"},"fresh":false}"#,
        r#"{"reason":"build-finished","success":true}"#,
    ] {
        renderer
            .feed_bytes(format!("{artifact}\r\n").as_bytes(), &stats)
            .unwrap();
    }
    renderer.present(now, &stats).unwrap();
    let panel_bytes = renderer.screen.output.len();
    assert!(panel_bytes > 0, "initial panel should be drawn");

    let harness_output = LINE.repeat(LINES);
    let harness_bytes = harness_output.len();
    for chunk in harness_output.chunks(CHUNK_SIZE) {
        now += STEP;
        renderer.feed_bytes(chunk, &stats).unwrap();
        renderer.present(now, &stats).unwrap();
    }
    renderer.finish_stream().unwrap();
    renderer.draw_summary(true, &stats).unwrap();

    let output = &renderer.screen.output;
    let total_written = output.len();
    let elapsed = now.saturating_duration_since(start);
    // Initial panel + one panel per elapsed frame interval + final summary.
    let expected_frames = 1 + (elapsed.as_nanos() / FRAME_INTERVAL.as_nanos()) as usize + 1;
    let ratio = total_written as f64 / harness_bytes as f64;
    let max_ratio = 1.0 + (panel_bytes * expected_frames) as f64 / harness_bytes as f64;
    let sync_begins = output
        .windows(b"\x1b[?2026h".len())
        .filter(|w| *w == b"\x1b[?2026h")
        .count();
    let sync_ends = output
        .windows(b"\x1b[?2026l".len())
        .filter(|w| *w == b"\x1b[?2026l")
        .count();
    assert_eq!(
        sync_begins, sync_ends,
        "DEC 2026 updates must stay balanced"
    );
    assert!(
        ratio <= max_ratio && ratio <= 1.1,
        "renderer wrote {total_written} bytes for {harness_bytes} harness bytes \
         (ratio {ratio:.2}x, max {max_ratio:.3}x; one panel = {panel_bytes} bytes, \
         {expected_frames} frames over {elapsed:?}, {sync_begins} sync updates)"
    );
    // Every harness line must survive in order.
    let harness_lines = output.windows(LINE.len()).filter(|w| *w == LINE).count();
    assert_eq!(
        harness_lines, LINES,
        "all harness output lines must survive"
    );
    println!(
        "pretty amplification: {total_written} / {harness_bytes} bytes = {ratio:.4}x \
         (max {max_ratio:.4}x; panel = {panel_bytes} bytes, {expected_frames} frames, \
         {sync_begins} sync updates)"
    );
}

#[test]
fn mid_frame_burst_erases_panel_once_and_passes_through_until_next_frame() {
    let mut frame = drawn_frame();
    let burst = b"0123456789abcdef\n".repeat(HELD_LIMIT / 17 + 1);
    let first = frame.write(&burst);
    assert_eq!(first, [ERASE.as_bytes(), burst.as_slice()].concat());
    assert_eq!(
        frame.drawn, 0,
        "panel stays off while mid-frame output streams"
    );

    // Subsequent mid-frame chunks pass straight through without erase or panel.
    assert_eq!(frame.write(b"more output\n"), b"more output\n");
    assert_eq!(frame.drawn, 0);

    // At the next frame, the panel returns below all output that passed through.
    assert_eq!(
        String::from_utf8(frame.draw(b"", "next\r\n".into(), 1)).unwrap(),
        "next\r\n"
    );
    assert_eq!(frame.drawn, 1);
}

#[test]
fn passed_through_trailing_cr_waits_for_lf_or_terminates_before_next_frame() {
    let start = Instant::now();
    let mut frame = Frame::default();
    assert_eq!(frame.write(b"50%\r"), b"50%\r");
    assert!(frame.awaiting_lf(start));
    assert_eq!(frame.write(b"\n"), b"\n");
    assert!(!frame.awaiting_lf(start));

    // A bare CR that never gets an LF terminates with LF before the next panel.
    assert_eq!(frame.write(b"60%\r"), b"60%\r");
    assert!(frame.awaiting_lf(start));
    assert!(!frame.awaiting_lf(start + CR_GRACE));
    assert_eq!(
        String::from_utf8(frame.draw(b"", "panel\r\n".into(), 1)).unwrap(),
        "\npanel\r\n"
    );
    // A late LF after the frame already ended the bare CR is swallowed.
    assert!(frame.write(b"\n").is_empty());
}

#[test]
fn state_change_is_drawn_within_one_frame_interval_without_early_redraws() {
    let args = vec!["test".into()];
    let mut renderer = Renderer::new(&args, Screen::with_output(Vec::new()), 110, 36);
    let stats = AgentStats::default;
    let start = Instant::now();

    renderer
        .feed_bytes(
            b"{\"reason\":\"build-finished\",\"success\":true}\r\n",
            &stats,
        )
        .unwrap();
    renderer.present(start, &stats).unwrap();
    let after_initial = renderer.screen.output.len();
    assert!(after_initial > 0);

    // Mid-frame state change + incomplete trailing line: no redraw before FRAME_INTERVAL.
    let mid = start + FRAME_INTERVAL / 2;
    renderer
        .feed_bytes(b"running 2 tests\r\ntest alpha ... ok\r\npartial", &stats)
        .unwrap();
    renderer.present(mid, &stats).unwrap();
    assert_eq!(
        renderer.screen.output.len(),
        after_initial,
        "panel must not redraw before the frame interval elapses"
    );

    // At one frame interval, the updated state is drawn even while an unrelated
    // incomplete line sits in decoder.pending.
    let next = start + FRAME_INTERVAL;
    renderer.present(next, &stats).unwrap();
    let tail = strip_ansi(&String::from_utf8_lossy(
        &renderer.screen.output[after_initial..],
    ));
    assert!(
        tail.contains("Tests (1/2)") && tail.contains("alpha"),
        "expected updated test state at next frame: {tail}"
    );
}

#[test]
fn child_line_split_across_a_frame_boundary_reaches_the_terminal_whole_above_the_next_panel() {
    let args = vec!["test".into(), "--test".into(), "custom".into()];
    let mut renderer = Renderer::new(&args, Screen::with_output(Vec::new()), 110, 36);
    let stats = AgentStats::default;
    let start = Instant::now();

    renderer
        .feed_bytes(
            b"{\"reason\":\"build-finished\",\"success\":true}\r\n",
            &stats,
        )
        .unwrap();
    renderer.present(start, &stats).unwrap();
    let after_initial = renderer.screen.output.len();
    assert!(after_initial > 0);

    // Chunk 1 delivers a finished line plus the first half of the next line.
    // Then the frame interval elapses and the panel draws while the first half
    // is still in decoder.pending.
    let frame1 = start + FRAME_INTERVAL;
    renderer
        .feed_bytes(b"before-line\nfirst-half ", &stats)
        .unwrap();
    renderer.present(frame1, &stats).unwrap();
    let after_frame1 = renderer.screen.output.len();
    assert!(
        after_frame1 > after_initial,
        "panel should draw at frame1 even while an incomplete line sits in decoder.pending"
    );

    let frame1_bytes = &renderer.screen.output[after_initial..after_frame1];
    let frame1_text = strip_ansi(&String::from_utf8_lossy(frame1_bytes));
    let before_pos = frame1_text
        .find("before-line\n")
        .expect("before-line should be emitted at frame1");
    let frame1_panel_pos = frame1_text
        .find("Build / cache")
        .expect("frame1 should draw the panel");
    assert!(
        before_pos < frame1_panel_pos,
        "before-line must appear above the frame1 panel"
    );
    assert!(
        !frame1_bytes
            .windows(b"first-half".len())
            .any(|w| w == b"first-half"),
        "incomplete first half must not leak into frame1 before its LF arrives"
    );

    // Chunk 2 arrives mid-frame with the rest of the split line and a following
    // line. Neither should trigger an early redraw before frame2.
    let mid = frame1 + FRAME_INTERVAL / 2;
    renderer
        .feed_bytes(b"second-half\nafter-line\n", &stats)
        .unwrap();
    renderer.present(mid, &stats).unwrap();
    assert_eq!(
        renderer.screen.output.len(),
        after_frame1,
        "completed line should wait for the next frame rather than repainting early"
    );

    // At frame2, the previous panel is erased, the reassembled line and the
    // following line go out whole and in order, and the new panel sits below.
    let frame2 = frame1 + FRAME_INTERVAL;
    renderer.present(frame2, &stats).unwrap();
    let frame2_bytes = &renderer.screen.output[after_frame1..];
    assert!(
        frame2_bytes.starts_with(b"\x1b[?2026h\r\x1b["),
        "frame2 must begin with a synchronized erase of the frame1 panel"
    );

    let whole_line = b"first-half second-half\n";
    let erase_end = frame2_bytes
        .windows(b"\x1b[J".len())
        .position(|w| w == b"\x1b[J")
        .map(|pos| pos + b"\x1b[J".len())
        .expect("frame2 must erase the frame1 panel before writing held output");
    let whole_pos = frame2_bytes
        .windows(whole_line.len())
        .position(|w| w == whole_line)
        .expect("split child line must reach the terminal whole, unbroken by panel bytes");
    let after_pos = frame2_bytes
        .windows(b"after-line\n".len())
        .position(|w| w == b"after-line\n")
        .expect("following line must appear in frame2");
    let frame2_panel_pos = frame2_bytes
        .windows(b"Build / cache".len())
        .position(|w| w == b"Build / cache")
        .expect("frame2 must redraw the panel below the output");

    assert_eq!(
        whole_pos, erase_end,
        "reassembled line must immediately follow the panel erase with no stray bytes"
    );
    assert_eq!(
        after_pos,
        whole_pos + whole_line.len(),
        "following line must immediately follow the reassembled line in order"
    );
    assert!(
        after_pos + b"after-line\n".len() < frame2_panel_pos,
        "frame2 panel must be drawn below the child output"
    );

    // Across the entire transcript, the first half appears exactly once, only as
    // part of the whole line, and DEC 2026 synchronized updates stay balanced.
    let output = &renderer.screen.output;
    assert_eq!(
        output
            .windows(b"first-half".len())
            .filter(|w| *w == b"first-half")
            .count(),
        1
    );
    assert_eq!(
        output
            .windows(whole_line.len())
            .filter(|w| *w == whole_line)
            .count(),
        1
    );
    let sync_begins = output
        .windows(b"\x1b[?2026h".len())
        .filter(|w| *w == b"\x1b[?2026h")
        .count();
    let sync_ends = output
        .windows(b"\x1b[?2026l".len())
        .filter(|w| *w == b"\x1b[?2026l")
        .count();
    assert_eq!(sync_begins, sync_ends);
}
