use std::process::ExitCode;

use cliptit_asr::cli::{CliAction, help_text, list_models_text, parse_args, version_text};
use cliptit_asr::{AsrError, CancelFlag, TranscribeRequest, install_signal_handler, run_and_write};

fn main() -> ExitCode {
    let action = match parse_args(std::env::args().skip(1)) {
        Ok(action) => action,
        Err(error) => {
            eprintln!("cliptit-asr: {error}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::Help => {
            print!("{}", help_text());
            ExitCode::SUCCESS
        }
        CliAction::Version => {
            println!("{}", version_text());
            ExitCode::SUCCESS
        }
        CliAction::ListModels => {
            print!("{}", list_models_text());
            ExitCode::SUCCESS
        }
        CliAction::Transcribe(args) => {
            let cancel = CancelFlag::new();
            if let Err(error) = install_signal_handler(cancel.clone()) {
                eprintln!("cliptit-asr: warning: {error}");
            }

            let request = TranscribeRequest {
                source_duration_ms: args.source_duration_ms,
                input_path: args.input,
                model_path: args.model,
                family: args.family,
                source_id: args.source_id,
                language: args.language,
                device: args.device,
                chunk_ms: args.chunk_ms,
                ffmpeg_program: args.ffmpeg,
                model_revision: args.model_revision,
            };

            match run_and_write(&request, &args.output, Some(&cancel)) {
                Ok(_) => ExitCode::SUCCESS,
                Err(AsrError::Cancelled) => {
                    eprintln!("cliptit-asr: cancelled");
                    ExitCode::from(130)
                }
                Err(error) => {
                    eprintln!("cliptit-asr: {error}");
                    ExitCode::from(1)
                }
            }
        }
    }
}
