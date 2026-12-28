#![allow(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::panic, clippy::unwrap_used))]

mod incident;
mod ownership;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use pulsebeam_core::auth::{
    ApiKey, ApiSigningKey, DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_SIGNING_KEY,
    DEVELOPMENT_PROJECT_ID, KeyRegistry, KeyRegistryEntry,
};
use pulsebeam_core::identity::{ApiKeyId, ParticipantId, ProjectId, RoomId};
use std::{
    io::Read,
    time::{SystemTime, UNIX_EPOCH},
};

use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Key(KeyConfig),
    /// Reconstruct observed lifecycles from an authorized NDJSON log export on stdin
    Incident(incident::IncidentArgs),
    /// Submit one JSON ownership request from stdin to the local operator socket
    Ownership(ownership::OwnershipArgs),
    /// Mint a bearer token for a local development server
    Token(TokenConfig),
}

#[derive(Args)]
struct KeyConfig {
    #[command(subcommand)]
    command: Option<KeyCommand>,
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Generate another API key for the project in a key registry read from stdin
    Rotate,
}

#[derive(Args)]
struct TokenConfig {
    #[arg(long)]
    room: RoomId,
    #[arg(long)]
    participant: ParticipantId,
    /// Token lifetime in seconds
    #[arg(long, default_value_t = 3_600)]
    ttl: u64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Key(config) => match config.command {
            None => generate_key()?,
            Some(KeyCommand::Rotate) => rotate_key()?,
        },
        Commands::Incident(config) => {
            config.run(std::io::stdin().lock(), std::io::stdout().lock())?;
        }
        Commands::Ownership(config) => {
            config.run(std::io::stdin().lock(), std::io::stdout().lock())?;
        }
        Commands::Token(config) => println!("{}", development_token(config)?),
    }
    Ok(())
}

fn mint_development_token(
    room: &RoomId,
    participant: &ParticipantId,
    expiration: u64,
) -> Result<String> {
    if room.as_str().contains('*') {
        anyhow::bail!("development tokens require a concrete room");
    }
    use pulsebeam_server::{Action, Grant, GrantSet};
    let grants = GrantSet::new(vec![Grant::new(
        vec![room.as_str().to_owned()],
        vec![
            Action::Join,
            Action::Publish,
            Action::Discover,
            Action::Subscribe,
        ],
        None,
        None,
        None,
    )?])?;
    let key = ApiKey::from_signing_key(
        *DEVELOPMENT_PROJECT_ID.as_bytes(),
        *DEVELOPMENT_API_KEY_ID.as_bytes(),
        &DEVELOPMENT_API_SIGNING_KEY,
    )?;
    Ok(pulsebeam_server::sign_participant_token(
        &key.to_secret_string(),
        &grants,
        participant.as_str(),
        expiration,
    )?
    .token)
}

fn development_token(config: TokenConfig) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs();
    development_token_at(config, now)
}

fn development_token_at(config: TokenConfig, now: u64) -> Result<String> {
    if config.ttl == 0 {
        anyhow::bail!("--ttl must be greater than zero");
    }
    let exp = now
        .checked_add(config.ttl)
        .context("token expiration exceeds the supported timestamp range")?;
    mint_development_token(&config.room, &config.participant, exp)
        .context("cannot mint development token")
}

fn random_signing_key() -> ApiSigningKey {
    let mut seed = [0u8; 32];
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    rand::Rng::fill_bytes(&mut rng, &mut seed);
    ApiSigningKey::from_seed(seed)
}

fn generate_key() -> Result<()> {
    let (api_key, registry) = create_api_key(ProjectId::new(), Vec::new(), random_signing_key())?;
    print_key_material(&api_key, &registry)
}

fn rotate_key() -> Result<()> {
    let mut json = String::new();
    std::io::stdin()
        .read_to_string(&mut json)
        .context("cannot read key registry from stdin")?;
    if json.trim().is_empty() {
        anyhow::bail!("key rotate requires key registry JSON on stdin");
    }
    let registry = KeyRegistry::parse_json(&json).context("invalid key registry on stdin")?;
    let (api_key, updated) = create_api_key(
        registry.project_id(),
        registry.keys().to_vec(),
        random_signing_key(),
    )?;
    print_key_material(&api_key, &updated)
}

fn create_api_key(
    project_id: ProjectId,
    mut keys: Vec<KeyRegistryEntry>,
    signing_key: ApiSigningKey,
) -> Result<(String, KeyRegistry)> {
    let key_id = ApiKeyId::new();
    let api_key =
        ApiKey::from_signing_key(*project_id.as_bytes(), *key_id.as_bytes(), &signing_key)?
            .to_secret_string();
    keys.push(KeyRegistryEntry {
        key_id,
        public_key: signing_key.public_key(),
    });
    Ok((api_key, KeyRegistry::new(project_id, keys)?))
}

fn print_key_material(api_key: &str, registry: &KeyRegistry) -> Result<()> {
    println!("API key (private; pass explicitly to your backend server SDK):");
    println!("{api_key}");
    println!();
    println!("Key registry (public; configure the PulseBeam server with this JSON):");
    println!("{}", registry.to_pretty_json()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use pulsebeam_core::auth::{
        DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID,
        KeyRegistryEntry, verify_participant_token,
    };

    fn development_registry() -> KeyRegistry {
        KeyRegistry::new(
            *DEVELOPMENT_PROJECT_ID,
            vec![KeyRegistryEntry {
                key_id: *DEVELOPMENT_API_KEY_ID,
                public_key: *DEVELOPMENT_API_PUBLIC_KEY,
            }],
        )
        .unwrap()
    }

    #[test]
    fn token_command_mints_only_the_development_profile() {
        let cli = Cli::try_parse_from([
            "pulsebeam-cli",
            "token",
            "--room",
            "general",
            "--participant",
            "alice",
            "--ttl",
            "1000",
        ])
        .unwrap();
        let Commands::Token(config) = cli.command else {
            panic!("token command must parse as token");
        };
        let token = development_token_at(config, 1_000).unwrap();
        let registry = development_registry();
        let verified =
            verify_participant_token(&registry, &token, RoomId::new("general").unwrap(), 1_999)
                .unwrap();
        assert_eq!(verified.participant_id.as_str(), "alice");
        assert_eq!(verified.expiry.unix_seconds(), 2_000);
        assert_eq!(
            serde_json::to_value(verified.grants).unwrap(),
            serde_json::json!([
                {"rooms":["general"],"allow":["join","publish","discover","subscribe"]}
            ])
        );

        let default_cli = Cli::try_parse_from([
            "pulsebeam-cli",
            "token",
            "--room",
            "general",
            "--participant",
            "alice",
        ])
        .unwrap();
        let Commands::Token(config) = default_cli.command else {
            panic!("token command must parse as token");
        };
        assert_eq!(config.ttl, 3_600);
        assert!(
            Cli::try_parse_from([
                "pulsebeam-cli",
                "token",
                "--room",
                "general",
                "--participant",
                "alice",
                "--signing-key",
                "secret",
            ])
            .is_err()
        );
    }

    #[test]
    fn token_command_rejects_zero_or_overflowing_ttl() {
        let config = TokenConfig {
            room: RoomId::new("general").unwrap(),
            participant: ParticipantId::new("alice").unwrap(),
            ttl: 0,
        };
        assert!(development_token_at(config, 1_000).is_err());
        let config = TokenConfig {
            room: RoomId::new("general").unwrap(),
            participant: ParticipantId::new("alice").unwrap(),
            ttl: 1,
        };
        assert!(development_token_at(config, u64::MAX).is_err());
    }

    #[test]
    fn key_command_is_argument_free_and_rotation_is_explicit() {
        let cli = Cli::try_parse_from(["pulsebeam-cli", "key"]).unwrap();
        let Commands::Key(config) = cli.command else {
            panic!("key command must parse");
        };
        assert!(config.command.is_none());

        let cli = Cli::try_parse_from(["pulsebeam-cli", "key", "rotate"]).unwrap();
        let Commands::Key(config) = cli.command else {
            panic!("key rotate command must parse");
        };
        assert!(matches!(config.command, Some(KeyCommand::Rotate)));

        assert!(Cli::try_parse_from(["pulsebeam-cli", "auth-key"]).is_err());
        assert!(Cli::try_parse_from(["pulsebeam-cli", "key", "--project-id", "anything"]).is_err());
        assert!(Cli::try_parse_from(["pulsebeam-cli", "key", "--output-dir", "auth"]).is_err());
    }

    #[test]
    fn key_generation_has_single_project_public_registry() {
        let project_id = ProjectId::new();
        let signing = ApiSigningKey::from_seed([7; 32]);
        let (api_key_text, registry) =
            create_api_key(project_id, Vec::new(), signing.clone()).unwrap();
        let api_key: ApiKey = api_key_text.parse().unwrap();

        assert_eq!(registry.project_id(), project_id);
        assert_eq!(registry.keys().len(), 1);
        assert_eq!(api_key.project_id_bytes(), project_id.as_bytes());
        assert_eq!(api_key.key_id_bytes(), registry.keys()[0].key_id.as_bytes());
        assert_eq!(api_key.signing_key(), signing);
        assert_eq!(registry.keys()[0].public_key, signing.public_key());

        let json = registry.to_pretty_json().unwrap();
        assert!(json.contains("\"projectId\""));
        assert!(json.contains("\"keyId\""));
        assert!(json.contains("\"publicKey\""));
        assert!(!json.contains(&api_key_text));
        assert!(!json.contains("signing"));
    }

    #[test]
    fn key_rotation_preserves_project_and_existing_public_keys() {
        let project_id = ProjectId::new();
        let (first_api_key, registry) =
            create_api_key(project_id, Vec::new(), ApiSigningKey::from_seed([8; 32])).unwrap();
        let first_key_id = registry.keys()[0].key_id;

        let (second_api_key, rotated) = create_api_key(
            registry.project_id(),
            registry.keys().to_vec(),
            ApiSigningKey::from_seed([9; 32]),
        )
        .unwrap();

        assert_eq!(rotated.project_id(), project_id);
        assert_eq!(rotated.keys().len(), 2);
        assert_eq!(rotated.keys()[0].key_id, first_key_id);
        assert_ne!(first_api_key, second_api_key);
        let second: ApiKey = second_api_key.parse().unwrap();
        assert_eq!(second.project_id_bytes(), project_id.as_bytes());
        assert_eq!(second.key_id_bytes(), rotated.keys()[1].key_id.as_bytes());
    }
}
