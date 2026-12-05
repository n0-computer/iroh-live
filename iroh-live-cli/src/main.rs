//! `irl`: publish and watch live media over iroh.

use clap::{Parser, Subcommand};

mod args;
mod backend;
mod call;
mod devices;
// The docs assume Linux-only sources such as `rpicam`, so their commands are checked on Linux.
#[cfg(all(test, target_os = "linux"))]
mod doc_commands;
mod keys;
mod playback;
mod publish;
mod rcan;
mod record;
mod rendition;
mod room;
mod run;
mod scan;
mod shutdown;
mod source;
mod source_spec;
mod transport;
mod ui;
mod watch;

/// Publish and watch live audio and video over iroh.
#[derive(Parser, Debug)]
#[command(name = "irl", about, version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// The `irl` subcommands.
#[derive(Subcommand, Debug)]
enum Command {
    /// Place or answer a one-to-one video call.
    Call(Box<args::CallArgs>),
    /// List cameras, displays, and audio devices.
    Devices,
    /// Print the public key of a stored key, creating the key on first use.
    Key(args::KeyArgs),
    /// Publish a capture device or a media file.
    Publish(Box<args::PublishArgs>),
    /// Mint or delegate rcan capability chains.
    #[command(subcommand)]
    Rcan(args::RcanCommand),
    /// Record a remote broadcast to a file, without a window.
    Record(Box<args::RecordArgs>),
    /// Join a room: publish, and watch everyone else.
    Room(Box<args::RoomArgs>),
    /// Run a multi-stream session described by a TOML file.
    Run(args::RunArgs),
    /// Subscribe to a remote broadcast and play it.
    #[command(visible_alias = "play")]
    Watch(Box<args::WatchArgs>),
}

/// Parses the command line and runs the chosen command.
fn main() -> n0_error::Result {
    // Logs go to stderr: stdout carries what scripts read, such as the key
    // `irl key` prints and the token `irl rcan mint` prints.
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();

    // Windowed commands set up inside `block_on`, then hand the main thread to
    // eframe with the runtime entered. `block_on` in an egui callback panics.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let result = match cli.command {
        Command::Call(args) => call::run(*args, &rt),
        Command::Devices => devices::run(&rt),
        Command::Key(args) => keys::run(&args),
        Command::Publish(args) => publish::run(*args, &rt),
        Command::Rcan(command) => rcan::run(&command),
        Command::Record(args) => record::run(*args, &rt),
        Command::Room(args) => room::run(*args, &rt),
        Command::Run(args) => run::run(args, &rt),
        Command::Watch(args) => watch::run(*args, &rt),
    };
    // Waits for the runtime's blocking tasks. After a Ctrl+C, the shutdown
    // watchdog bounds the wait.
    shutdown::step("stopping the runtime");
    drop(rt);
    result
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::{Cli, Command};

    /// Returns an endpoint id and broadcast name to use instead of a ticket.
    fn endpoint_and_name() -> (String, String) {
        let id = iroh::SecretKey::generate().public();
        (id.to_string(), "hello".to_string())
    }

    #[test]
    fn the_command_tree_is_valid() {
        // clap validates `#[arg]` attributes only when it builds the command.
        // Without this test a mistake panics at the user.
        Cli::command().debug_assert();
    }

    #[test]
    fn the_cli_reference_names_every_flag() {
        // The reference is written by hand. This keeps it from missing a
        // flag that a subcommand gains.
        let reference = include_str!("../../docs/reference/cli.md");
        let mut missing = Vec::new();
        for command in Cli::command().get_subcommands() {
            if !reference.contains(&format!("## `irl {}`", command.get_name())) {
                missing.push(format!("the `irl {}` section", command.get_name()));
            }
            for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
                let Some(long) = arg.get_long() else { continue };
                if long != "help" && !reference.contains(&format!("`--{long}")) {
                    missing.push(format!("`irl {} --{long}`", command.get_name()));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "docs/reference/cli.md does not mention: {}",
            missing.join(", ")
        );
    }

    #[test]
    fn watch_and_record_name_a_broadcast_the_same_way() {
        let (id, name) = endpoint_and_name();

        let cli = Cli::try_parse_from(["irl", "watch", "--endpoint-id", &id, "--name", &name])
            .expect("the pair is one of the two accepted forms");
        let Command::Watch(args) = cli.command else {
            panic!("expected watch");
        };
        assert_eq!(
            args.remote.ticket().expect("resolves").path().as_str(),
            format!("live/{id}/{name}")
        );

        let cli = Cli::try_parse_from(["irl", "record", "--endpoint-id", &id, "--name", &name])
            .expect("record accepts exactly what watch does");
        let Command::Record(args) = cli.command else {
            panic!("expected record");
        };
        assert_eq!(
            args.remote.ticket().expect("resolves").path().as_str(),
            format!("live/{id}/{name}")
        );
    }

    #[test]
    fn a_broadcast_named_no_way_at_all_is_rejected() {
        let cli = Cli::try_parse_from(["irl", "watch"]).expect("clap accepts no arguments");
        let Command::Watch(args) = cli.command else {
            panic!("expected watch");
        };
        let err = args.remote.ticket().expect_err("nothing names a broadcast");
        assert!(
            err.to_string().contains("--endpoint-id"),
            "unexpected: {err}"
        );
    }

    /// The token flags need `--relay`, and each token takes one source.
    #[test]
    fn the_token_flags_need_a_relay_and_one_source() {
        let relay = iroh::SecretKey::generate().public().to_string();
        for (flags, valid) in [
            ("--relay-token a", false),
            ("--relay-token-file a", false),
            ("--viewer-token a", false),
            ("--relay RELAY --relay-token a --relay-token-file b", false),
            (
                "--relay RELAY --viewer-token a --viewer-token-file b",
                false,
            ),
            ("--relay RELAY --relay-token-file a --viewer-token b", true),
        ] {
            let flags = flags.replace("RELAY", &relay);
            let args = ["irl", "publish"].into_iter().chain(flags.split(' '));
            assert_eq!(Cli::try_parse_from(args).is_ok(), valid, "{flags}");
        }
    }

    /// `--path` replaces the `live/<id>/<name>` path, and conflicts with `--name`.
    #[test]
    fn a_publish_path_replaces_the_name() {
        let cli = Cli::try_parse_from(["irl", "publish", "--path", "channel/main"])
            .expect("a path without a name");
        let Command::Publish(args) = cli.command else {
            panic!("expected publish");
        };
        let id = iroh::SecretKey::generate().public();
        assert_eq!(
            args.transport.path(id).expect("a path").as_str(),
            "channel/main"
        );
        assert!(
            Cli::try_parse_from(["irl", "publish", "--path", "a", "--name", "b"]).is_err(),
            "--path and --name both name the broadcast"
        );
        let relay = id.to_string();
        assert!(
            Cli::try_parse_from([
                "irl",
                "publish",
                "--path",
                "a",
                "--relay",
                &relay,
                "--viewer-token",
                "a.signed.jwt",
            ])
            .is_err(),
            "--path prints no ticket to put a viewer token in"
        );
    }

    /// The viewers' token is kept apart from the publisher's own.
    #[test]
    fn the_viewer_token_stays_apart_from_the_relay_token() {
        let relay = iroh::SecretKey::generate().public().to_string();
        let cli = Cli::try_parse_from([
            "irl",
            "publish",
            "--relay",
            &relay,
            "--relay-token",
            "publisher",
            "--viewer-token",
            "viewer",
            "--key",
            "camera",
        ])
        .expect("both tokens and a key");
        let Command::Publish(args) = cli.command else {
            panic!("expected publish");
        };
        let viewer = args.transport.viewer_token().expect("a valid token");
        assert_eq!(viewer.as_ref().map(|token| token.as_str()), Some("viewer"));
        let own = args
            .transport
            .relay_token_from(None)
            .expect("a valid token");
        assert_eq!(own.as_ref().map(|token| token.as_str()), Some("publisher"));
        assert_eq!(args.transport.key.as_deref(), Some("camera"));
    }

    /// A viewer token equal to the node's own relay token is refused.
    #[test]
    fn the_viewer_token_is_not_the_relay_token() {
        let relay = iroh::SecretKey::generate().public().to_string();
        let cli = Cli::try_parse_from([
            "irl",
            "publish",
            "--relay",
            &relay,
            "--relay-token",
            "same",
            "--viewer-token",
            "same",
        ])
        .expect("both tokens");
        let Command::Publish(args) = cli.command else {
            panic!("expected publish");
        };
        let err = args.transport.viewer_token().expect_err("the relay token");
        assert!(err.to_string().contains("own relay token"), "{err}");
    }

    /// An empty prefix and a TTL in `M` are refused, and `--subscribe-all` reads every path.
    #[test]
    fn rcan_grants_are_spelled_without_surprises() {
        let to = iroh::SecretKey::generate().public().to_string();
        let parses = |extra: &[&str]| {
            let args = ["irl", "rcan", "mint", "--key", "team", "--to", &to];
            Cli::try_parse_from(args.iter().chain(extra)).is_ok()
        };
        assert!(parses(&["--subscribe", "live"]));
        assert!(!parses(&["--subscribe", ""]), "an empty prefix");
        assert!(!parses(&["--publish", " "]), "a blank prefix");
        assert!(parses(&["--subscribe-all"]));
        assert!(!parses(&["--subscribe-all", "--subscribe", "live"]));
        assert!(parses(&["--all", "--ttl", "15m"]));
        assert!(!parses(&["--all", "--ttl", "15M"]), "months");
        assert!(parses(&["--all", "--ttl", "2months"]));
    }

    /// `IRL_RELAY_TOKEN` yields to either flag, and counts only with `--relay`.
    #[test]
    fn the_relay_token_variable_yields_to_the_flags() {
        let token = |args: &[&str], var: &str| {
            let cli = Cli::try_parse_from(args).expect("clap accepts the flags");
            let Command::Publish(args) = cli.command else {
                panic!("expected publish");
            };
            args.transport
                .relay_token_from(Some(var.to_owned()))
                .expect("a valid token")
                .map(|token| token.as_str().to_owned())
        };
        let relay = iroh::SecretKey::generate().public().to_string();
        let file = std::env::temp_dir().join(format!("irl-token-{relay}.jwt"));
        std::fs::write(&file, "from-file\n").expect("writes the token");
        let file_arg = file.to_str().expect("a UTF-8 temp path");

        let with_file = [
            "irl",
            "publish",
            "--relay",
            &relay,
            "--relay-token-file",
            file_arg,
        ];
        assert_eq!(token(&with_file, "from-var").as_deref(), Some("from-file"));
        let inline = [
            "irl",
            "publish",
            "--relay",
            &relay,
            "--relay-token",
            "inline",
        ];
        assert_eq!(token(&inline, "from-var").as_deref(), Some("inline"));
        let var_only = ["irl", "publish", "--relay", &relay];
        assert_eq!(token(&var_only, "from-var").as_deref(), Some("from-var"));
        assert_eq!(token(&["irl", "publish"], "from-var"), None);
        std::fs::remove_file(&file).ok();
    }

    #[test]
    fn the_endpoint_id_needs_a_name() {
        let (id, _) = endpoint_and_name();
        Cli::try_parse_from(["irl", "watch", "--endpoint-id", &id])
            .expect_err("--endpoint-id alone does not name a broadcast");
    }

    /// `--scan` names the broadcast, so no ticket is needed.
    #[test]
    fn scanning_stands_in_for_a_ticket() {
        let cli = Cli::try_parse_from(["irl", "watch", "--scan"])
            .expect("--scan supplies the ticket the camera is about to read");
        let Command::Watch(args) = cli.command else {
            panic!("expected watch");
        };
        assert!(args.scan);
        assert!(args.remote.ticket().is_err(), "nothing named a broadcast");
    }

    /// The scan screen is a window, and `--no-video` opens none.
    #[test]
    fn scanning_and_no_video_are_rejected_together() {
        Cli::try_parse_from(["irl", "watch", "--scan", "--no-video"])
            .expect_err("a scan needs a window to draw the camera in");
    }

    /// A `file:` video brings its own audio unless `--audio` names another.
    #[test]
    fn a_file_video_brings_its_audio() {
        let cli = Cli::try_parse_from(["irl", "publish", "--video", "file:clip.mp4:loop"])
            .expect("a file video parses");
        let Command::Publish(args) = cli.command else {
            panic!("expected publish");
        };
        assert!(!args.capture.reencode);
        assert_eq!(args.capture.audio_arg().to_string(), "file:clip.mp4:loop");
    }

    /// Parses `irl publish` with `flags` after a `file:` video.
    fn publish_file(flags: &[&str]) -> Result<crate::args::PublishArgs, clap::Error> {
        let base = ["irl", "publish", "--video", "file:clip.mp4"];
        let cli = Cli::try_parse_from(base.iter().chain(flags))?;
        let Command::Publish(args) = cli.command else {
            panic!("expected publish");
        };
        Ok(*args)
    }

    /// A flag only an encoder acts on decodes the file, as `--reencode` does.
    #[test]
    fn encoding_flags_imply_reencode() {
        for flags in [
            &["--codec", "h265"][..],
            &["--encoder", "hw"],
            &["--renditions", "360p"],
            &["--bitrate", "1000000"],
            &["--fps", "25"],
            &["--audio-codec", "pcm"],
        ] {
            let args = publish_file(flags).expect("the flags parse");
            assert!(
                args.capture.reencodes().expect("no --no-reencode"),
                "{flags:?}"
            );
        }
        let args = publish_file(&[]).expect("a file video parses");
        assert!(!args.capture.reencodes().expect("no flags"));
    }

    /// `--no-reencode` refuses an encoding flag and contradicts `--reencode`.
    #[test]
    fn no_reencode_refuses_encoding_flags() {
        let args = publish_file(&["--no-reencode", "--width", "640", "--codec", "h265"])
            .expect("clap leaves the check to the source");
        let err = args
            .capture
            .reencodes()
            .expect_err("the flags need an encoder");
        assert!(err.to_string().contains("--codec, --width"), "{err}");
        publish_file(&["--no-reencode", "--reencode"]).expect_err("the two conflict");
    }
}
