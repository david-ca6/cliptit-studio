use anyhow::{Result, bail};
use std::path::PathBuf;

pub const HELP: &str = "CliptIt Studio - a source workspace for VTuber clippers

Usage: cliptit-studio [OPTIONS]

  --demo                 Open the labeled synthetic demo
  --project PATH         Open a .cliptit.json project
  --scripting-api        Enable the local API for this process
  --api-port PORT        Select a loopback port (default: random)
  --headless             Run the command engine without a window
  --command JSON         Execute one API command and print JSON
  --wait                 Wait for a one-shot start_job or prepare_source command
  --save PATH            Save the project after a successful batch command
  --settings PATH        Select a settings file
  --doctor               Report local tool and Python package setup as JSON
  --help                 Show this help

Prepare one stream link (media, chat, waveform, transcript, classes, graphs):
  cliptit-studio --command '{\"command\":\"prepare_source\",\"url\":\"https://www.twitch.tv/videos/ID\"}' --wait --save out.cliptit.json
  Missing models stop with needs_setup and their sizes and licenses. Add
  \"allow_model_download\":true and \"install_dependencies\":true to consent.
  CLIPTIT_MODEL_DIRS adds local model folders to the search roots.
  Preparations live only in the process that started them. To continue in a
  new batch run, run prepare_source again; completed results are reused.

With --scripting-api, stdout receives one JSON record with URL, port, and token.
Logs go to stderr. API access requires Authorization: Bearer <token>.
Build without the window stack: cargo build -p cliptit-studio --no-default-features

Rune UI tools (GUI builds): --snap PATH, --tree PATH, --script PATH, --size WIDTHxHEIGHT
";

#[derive(Default, Debug)]
pub struct Options {
    pub demo: bool,
    pub headless: bool,
    pub scripting_api: bool,
    pub api_port: Option<u16>,
    pub project: Option<PathBuf>,
    pub settings: Option<PathBuf>,
    pub command: Option<String>,
    pub wait: bool,
    pub save: Option<PathBuf>,
    pub help: bool,
    pub doctor: bool,
}

impl Options {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self> {
        let args: Vec<_> = args.into_iter().collect();
        let mut result = Self::default();
        let mut i = 0;
        while i < args.len() {
            let (name, inline) = args[i]
                .split_once('=')
                .map_or((args[i].as_str(), None), |(k, v)| (k, Some(v)));
            let mut value = || -> Result<String> {
                if let Some(v) = inline {
                    return Ok(v.to_owned());
                }
                i += 1;
                args.get(i)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("{name} requires a value"))
            };
            match name {
                "--demo" => result.demo = true,
                "--headless" => result.headless = true,
                "--scripting-api" => result.scripting_api = true,
                "--wait" => result.wait = true,
                "--help" | "-h" => result.help = true,
                "--doctor" => result.doctor = true,
                "--api-port" => {
                    result.api_port = Some(
                        value()?
                            .parse()
                            .map_err(|_| anyhow::anyhow!("--api-port must be 0 through 65535"))?,
                    )
                }
                "--project" => result.project = Some(value()?.into()),
                "--settings" => result.settings = Some(value()?.into()),
                "--save" => result.save = Some(value()?.into()),
                "--command" => result.command = Some(value()?),
                // Rune parses these flags itself. Keep them out of the editor command path.
                "--snap" | "--script" | "--scene" | "--size" | "--at" | "--scale" | "--out"
                | "--crop" | "--tree" => {
                    let _ = value()?;
                }
                "--cpu" | "--realtime" | "--keys" | "--pointer" => {}
                _ => bail!("unknown option {name}; use --help"),
            }
            if inline.is_some()
                && matches!(
                    name,
                    "--demo"
                        | "--headless"
                        | "--scripting-api"
                        | "--wait"
                        | "--doctor"
                        | "--tree"
                        | "--help"
                        | "-h"
                )
            {
                bail!("{name} does not take a value");
            }
            i += 1;
        }
        if result.demo && result.project.is_some() {
            bail!("choose --demo or --project");
        }
        if result.wait && result.command.is_none() {
            bail!("--wait requires --command");
        }
        if let Some(path) = &result.save
            && (result.command.is_none() || path.as_os_str().is_empty())
        {
            bail!("--save PATH requires --command and a nonempty project path");
        }
        if result.command.is_some() && result.scripting_api {
            bail!(
                "--command is batch mode; use --wait for jobs, or start --scripting-api and send commands over HTTP"
            );
        }
        if result.api_port.is_some() && !result.scripting_api {
            bail!("--api-port requires --scripting-api");
        }
        if result.doctor
            && (result.demo
                || result.project.is_some()
                || result.command.is_some()
                || result.scripting_api)
        {
            bail!(
                "--doctor is a standalone setup check; do not combine it with project, command, or API startup"
            );
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(values: &[&str]) -> Result<Options> {
        Options::parse(values.iter().map(|x| x.to_string()))
    }
    #[test]
    fn parses_agent_startup_and_rejects_invalid_port() {
        let options = parse(&["--headless", "--scripting-api", "--api-port=0"]).unwrap();
        assert!(options.headless && options.scripting_api);
        assert_eq!(options.api_port, Some(0));
        assert!(parse(&["--api-port", "65536", "--scripting-api"]).is_err());
        assert!(parse(&["--headless=true"]).is_err());
        assert!(parse(&["--scripting-api", "--command", "{\"command\":\"pause\"}"]).is_err());
    }
    #[test]
    fn doctor_is_a_standalone_check_with_optional_settings_path() {
        assert!(
            parse(&["--doctor", "--settings", "/tmp/settings.json"])
                .unwrap()
                .doctor
        );
        for values in [
            &["--doctor=true"][..],
            &["--doctor", "--demo"],
            &["--doctor", "--scripting-api"],
            &["--doctor", "--command", "{}"],
        ] {
            assert!(parse(values).is_err());
        }
    }
    #[test]
    fn paths_and_json_are_literal_arguments() {
        let options = parse(&[
            "--project",
            "/tmp/a b.json",
            "--command",
            "{\"command\":\"pause\"}",
        ])
        .unwrap();
        assert_eq!(options.project, Some(PathBuf::from("/tmp/a b.json")));
        assert_eq!(options.command.as_deref(), Some("{\"command\":\"pause\"}"));
        assert!(parse(&["--project"]).is_err());
        assert!(parse(&["--demo", "--project=x"]).is_err());
    }
    #[test]
    fn batch_save_requires_a_command_and_keeps_the_literal_destination() {
        let options = parse(&[
            "--command",
            "{\"command\":\"pause\"}",
            "--save",
            "/tmp/result with spaces.json",
        ])
        .unwrap();
        assert_eq!(
            options.save,
            Some(PathBuf::from("/tmp/result with spaces.json"))
        );
        assert!(parse(&["--save", "/tmp/project.json"]).is_err());
        assert!(parse(&["--command", "{}", "--save="]).is_err());
        assert!(parse(&["--command", "{}", "--save"]).is_err());
    }
}
