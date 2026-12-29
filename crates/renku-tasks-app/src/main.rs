// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

#![forbid(unsafe_code)]

use gpui::{AppContext, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use gpui_renku::RenkuPlatform;
use renku_calendar_core::datetime::CivilDate;
use renku_calendar_core::fs_util::validate_abs_path;
use renku_calendar_core::i18n::Catalog;
use renku_calendar_core::model::TASKS_APP_SIGNATURE;
use renku_kit::HaikuTheme;
use renku_tasks_app::cli::{is_cli_subcommand, print_help, run_cli};
use renku_tasks_app::ui::{TasksLaunchConfig, TasksView};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = raw_args.first() {
        if first == "-h" || first == "--help" {
            print_help();
            return ExitCode::SUCCESS;
        }
        if is_cli_subcommand(first) {
            return match run_cli(first, &raw_args[1..]) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    ExitCode::FAILURE
                }
            };
        }
    }

    let mut force_dark: Option<bool> = None;
    let mut locale_override: Option<String> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut e2e_actions_path: Option<PathBuf> = None;
    let mut reference_date: Option<CivilDate> = None;
    let mut demo_mode = false;
    let mut headless_frames: Option<u32> = None;

    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "--dark" => force_dark = Some(true),
            "--light" => force_dark = Some(false),
            "--demo" => demo_mode = true,
            "--locale" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --locale");
                    return ExitCode::FAILURE;
                };
                locale_override = Some(v.clone());
                i += 1;
            }
            "--data-dir" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --data-dir");
                    return ExitCode::FAILURE;
                };
                match validate_abs_path(v, "--data-dir") {
                    Ok(p) => data_dir = Some(p),
                    Err(e) => {
                        eprintln!("[ERROR] {e}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 1;
            }
            "--e2e-actions" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --e2e-actions");
                    return ExitCode::FAILURE;
                };
                match validate_abs_path(v, "--e2e-actions") {
                    Ok(p) => e2e_actions_path = Some(p),
                    Err(e) => {
                        eprintln!("[ERROR] {e}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 1;
            }
            "--date" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --date");
                    return ExitCode::FAILURE;
                };
                let Some(d) = CivilDate::parse(v) else {
                    eprintln!("[ERROR] invalid --date '{v}'");
                    return ExitCode::FAILURE;
                };
                reference_date = Some(d);
                i += 1;
            }
            "--headless-frames" => {
                let Some(v) = raw_args.get(i + 1) else {
                    eprintln!("[ERROR] missing value for --headless-frames");
                    return ExitCode::FAILURE;
                };
                let Ok(n) = v.parse::<u32>() else {
                    eprintln!("[ERROR] invalid --headless-frames '{v}'");
                    return ExitCode::FAILURE;
                };
                headless_frames = Some(n.clamp(1, 300));
                i += 1;
            }
            other => {
                eprintln!("[ERROR] unknown option '{other}' (run with --help)");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let catalog = Catalog::load_for_locale(locale_override.as_deref());
    let platform = if let Some(frames) = headless_frames {
        RenkuPlatform::new_headless_software(frames)
    } else {
        match RenkuPlatform::new(TASKS_APP_SIGNATURE) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Failed to initialize RenkuPlatform: {e}");
                return ExitCode::FAILURE;
            }
        }
    };

    Application::with_platform(platform).run(move |cx| {
        let mut theme = match force_dark {
            Some(true) => HaikuTheme::dark(),
            Some(false) => HaikuTheme::light(),
            None if headless_frames.is_some() => HaikuTheme::light(),
            None => HaikuTheme::from_system(),
        };
        if headless_frames.is_none() && force_dark.is_some() {
            let sys = HaikuTheme::from_system();
            theme.plain_font_size = sys.plain_font_size;
            theme.bold_font_size = sys.bold_font_size;
        }

        let ui_scale = (theme.plain_font_size / 12.0).clamp(1.0, 2.0);
        let (max_w, max_h) = cx
            .primary_display()
            .map(|d| {
                let sz = d.bounds().size;
                (
                    (f32::from(sz.width) - 48.0).max(640.0),
                    (f32::from(sz.height) - 96.0).max(480.0),
                )
            })
            .unwrap_or((1040.0, 640.0));
        let win_w = (1040.0 * ui_scale).round().min(max_w);
        let win_h = (640.0 * ui_scale).round().min(max_h);
        let bounds = Bounds::centered(None, size(px(win_w), px(win_h)), cx);

        let window_title = catalog.tr("Tasks").to_string();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(window_title.into()),
                ..Default::default()
            }),
            focus: true,
            show: true,
            ..Default::default()
        };

        let cfg = TasksLaunchConfig {
            data_dir,
            e2e_actions_path,
            reference_date,
            demo_mode,
        };
        cx.open_window(options, move |window, cx| {
            window.set_rem_size(px(16.0 * ui_scale));
            cx.new(|cx| TasksView::new(theme, catalog, cfg, window, cx))
        })
        .detach();
    });

    ExitCode::SUCCESS
}
