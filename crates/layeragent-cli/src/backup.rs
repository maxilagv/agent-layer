use anyhow::Result;
use clap::Subcommand;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum BackupCommand {
    /// Generate a signing key; keep it outside the runtime home. Pin the printed public key for verification.
    SigningKeygen {
        #[arg(long)]
        output: PathBuf,
    },
    /// Generate a private age identity. Store it outside your runtime home.
    Keygen {
        #[arg(long)]
        identity: PathBuf,
    },
    /// Snapshot the stopped runtime into an authenticated age-encrypted archive.
    Create {
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        recipient: String,
        #[arg(long)]
        signing_key: PathBuf,
    },
    /// Decrypt and verify every checksum without restoring data.
    Verify {
        #[arg(long)]
        trusted_signer: String,
        #[arg(long)]
        archive: PathBuf,
        #[arg(long)]
        identity: PathBuf,
    },
    /// Restore into a new, nonexistent home; reconnect credentials afterwards.
    Restore {
        #[arg(long)]
        trusted_signer: String,
        #[arg(long)]
        archive: PathBuf,
        #[arg(long)]
        identity: PathBuf,
        #[arg(long)]
        destination: PathBuf,
    },
    /// Delete older archives matching layeragent-backup-<20 digit timestamp>.age.
    Retain {
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        keep: usize,
    },
}
/// Backup keys never live in the runtime home: an archive of that home, or
/// anyone who can read it, would otherwise hold the key that protects it.
fn outside_home(home: &Path, key: &Path, what: &str) -> Result<()> {
    if let Ok(home) = home.canonicalize() {
        let parent = key
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        anyhow::ensure!(
            !parent.canonicalize()?.starts_with(home),
            "{what} must be outside the runtime home"
        );
    }
    Ok(())
}
pub fn dispatch(home: &Path, command: BackupCommand) -> Result<()> {
    use layeragent_storage::backup;
    match command {
        BackupCommand::SigningKeygen { output } => {
            outside_home(home, &output, "signing key")?;
            println!("{}", backup::signing_keygen(&output)?);
            return Ok(());
        }
        BackupCommand::Keygen { identity } => {
            outside_home(home, &identity, "identity")?;
            println!("{}", backup::keygen(&identity)?);
            return Ok(());
        }
        BackupCommand::Retain { directory, keep } => {
            println!(
                "Removed {} old encrypted archives",
                backup::retain(&directory, keep)?
            );
            return Ok(());
        }
        command => {
            let manifest = match command {
                BackupCommand::Create {
                    output,
                    recipient,
                    signing_key,
                } => backup::create(home, &output, &recipient, &signing_key)?,
                BackupCommand::Verify {
                    archive,
                    identity,
                    trusted_signer,
                } => backup::verify(&archive, &identity, &trusted_signer)?,
                BackupCommand::Restore {
                    archive,
                    identity,
                    destination,
                    trusted_signer,
                } => backup::restore(&archive, &identity, &destination, &trusted_signer)?,
                _ => unreachable!(),
            };
            // Manifest reveals names and hashes only after explicit verification;
            // configuration and file contents are never printed.
            println!("{}", serde_json::to_string_pretty(&manifest)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backup_keys_are_never_written_inside_the_runtime_home() -> Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join("nested"))?;
        for inside in [home.join("signing.key"), home.join("nested/signing.key")] {
            let refused = dispatch(
                &home,
                BackupCommand::SigningKeygen {
                    output: inside.clone(),
                },
            );
            assert!(refused.is_err(), "{inside:?}");
            assert!(!inside.exists());
            let refused = dispatch(
                &home,
                BackupCommand::Keygen {
                    identity: inside.clone(),
                },
            );
            assert!(refused.is_err(), "{inside:?}");
            assert!(!inside.exists());
        }
        dispatch(
            &home,
            BackupCommand::SigningKeygen {
                output: root.path().join("signing.key"),
            },
        )?;
        assert!(root.path().join("signing.key").exists());
        Ok(())
    }
}
