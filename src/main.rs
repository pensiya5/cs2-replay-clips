use std::process::ExitCode;

use cs2_replay_clips::cli::{self, CliAction};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_none() {
        #[cfg(feature = "gui")]
        {
            return match cs2_replay_clips::gui::run_with_options(cli::GuiLaunchOptions::default()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("cs2-replay-clips: {error}");
                    ExitCode::FAILURE
                }
            };
        }
    }

    match cli::run(args) {
        Ok(CliAction::Exit) => ExitCode::SUCCESS,
        Ok(CliAction::LaunchGui(options)) => {
            #[cfg(feature = "gui")]
            {
                match cs2_replay_clips::gui::run_with_options(*options) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => {
                        eprintln!("cs2-replay-clips: {error}");
                        ExitCode::FAILURE
                    }
                }
            }
            #[cfg(not(feature = "gui"))]
            {
                let _ = options;
                eprintln!("cs2-replay-clips: GUI отключён при сборке (добавьте --features gui)");
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("cs2-replay-clips: {error}");
            ExitCode::FAILURE
        }
    }
}
