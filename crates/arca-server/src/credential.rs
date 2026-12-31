//! Credential bootstrap utilities.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::Context as _;

pub use arca_core::credential::generate_credential;
use arca_core::credential::lockout_reason;
use arca_core::store::{CredentialStore, UserStore};
use arca_core::types::Credential;

/// File in the data directory that holds the generated root credential until
/// `arca credential initial` reads it. The secret key never goes to the log.
const INITIAL_CREDENTIAL_FILE: &str = "root-credential";

const ACCESS_KEY_LABEL: &str = "Access Key: ";
const SECRET_KEY_LABEL: &str = "Secret Key: ";

/// Ensures at least one active credential exists.
///
/// If `ARCA_ROOT_ACCESS_KEY` and `ARCA_ROOT_SECRET_KEY` environment variables
/// are both set (and not empty) and no active credentials exist, uses those values.
/// Otherwise generates random credentials, and leaves them in a file only the
/// server's user can read.
pub async fn ensure_root_credential(
    store: &dyn CredentialStore,
    data_dir: &Path,
) -> anyhow::Result<()> {
    // Empty counts as unset: `ARCA_ROOT_ACCESS_KEY=` in an env file must not
    // create a root credential with an empty key.
    let env = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let from_env = env("ARCA_ROOT_ACCESS_KEY").zip(env("ARCA_ROOT_SECRET_KEY"));
    ensure_root_credential_with(store, data_dir, from_env).await
}

async fn ensure_root_credential_with(
    store: &dyn CredentialStore,
    data_dir: &Path,
    from_env: Option<(String, String)>,
) -> anyhow::Result<()> {
    let count = store.count_active_credentials().await?;
    if count > 0 {
        tracing::info!(count, "Active credentials found");
        remove_stale_initial_credential(store, data_dir).await;
        return Ok(());
    }

    if let Some((access_key_id, secret_access_key)) = from_env {
        tracing::info!("Using root credential from environment variables");
        store
            .put_credential(&Credential {
                access_key_id,
                secret_access_key,
                description: "root credential (from env)".to_string(),
                created_at: chrono::Utc::now(),
                active: true,
                user_id: "root".to_string(),
            })
            .await?;
        remove_stale_initial_credential(store, data_dir).await;
        return Ok(());
    }

    tracing::info!("No credentials found, generating root credential");
    let cred = generate_credential("auto-generated root credential", "root");

    // The file comes first: a credential nobody can read would lock everyone
    // out. A file left by a crash in between is replaced on the next start.
    let path = write_initial_credential(data_dir, &cred)?;
    if let Err(e) = store.put_credential(&cred).await {
        let _ = std::fs::remove_file(&path);
        return Err(e.into());
    }

    println!();
    println!("========================================");
    println!("  Root credential created automatically");
    println!("========================================");
    println!("  Access Key: {}", cred.access_key_id);
    println!("  The secret key is in {}", path.display());
    println!("  This command shows it once and deletes the file:");
    println!("    arca credential initial");
    println!("========================================");
    println!();

    Ok(())
}

/// Prints the generated root credential and deletes its file. The file is
/// kept if the output cannot be written.
pub fn show_initial_credential(data_dir: &Path, out: &mut dyn std::io::Write) -> anyhow::Result<()> {
    let path = data_dir.join(INITIAL_CREDENTIAL_FILE);
    let content = match read_own_file(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
            "{} does not exist: the root credential was already shown, or it was not generated \
             by this server. If it is lost, create another one with `arca credential add`.",
            path.display()
        ),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    out.write_all(content.as_bytes())?;
    out.flush()?;
    std::fs::remove_file(&path)
        .with_context(|| format!("deleting {}: delete it by hand", path.display()))
}

/// Reads `path` only if it is a regular file with no other name.
///
/// The directory belongs to the server's user, and the command may be run as
/// root: it must not be tricked into showing a file that user cannot read. The
/// checks are on the open file, so swapping `path` meanwhile gains nothing: a
/// symbolic link opens a file that is not the one `path` names, a hard link
/// one with two names.
fn read_own_file(path: &Path) -> std::io::Result<String> {
    let refuse = || std::io::Error::other("not a regular file, or a link to another one");
    // Before opening: opening a FIFO would block.
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(refuse());
    }
    let mut file = std::fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let opened = file.metadata()?;
        let named = std::fs::symlink_metadata(path)?;
        let same = (opened.dev(), opened.ino()) == (named.dev(), named.ino());
        if !opened.is_file() || !same || opened.nlink() != 1 {
            return Err(refuse());
        }
    }
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

/// Deletes a credential, unless its loss would lock everybody out. Returns
/// false if it does not exist.
pub async fn remove_credential(
    credentials: &dyn CredentialStore,
    users: &dyn UserStore,
    access_key_id: &str,
) -> anyhow::Result<bool> {
    let Some(cred) = credentials.get_credential(access_key_id).await? else {
        return Ok(false);
    };
    let all = credentials.list_credentials().await?;
    if let Some(what) = lockout_reason(&cred, &all, &users.list_users().await?) {
        anyhow::bail!(
            "Cannot delete the {what}. Create another one first with `arca credential add`."
        );
    }
    Ok(credentials.delete_credential(access_key_id).await?)
}

fn write_initial_credential(data_dir: &Path, cred: &Credential) -> anyhow::Result<PathBuf> {
    let path = data_dir.join(INITIAL_CREDENTIAL_FILE);
    let write = || -> std::io::Result<()> {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        // The mode is set at creation: the file is never readable by others.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        write!(
            file,
            "{ACCESS_KEY_LABEL}{}\n{SECRET_KEY_LABEL}{}\n",
            cred.access_key_id, cred.secret_access_key
        )?;
        file.sync_all()?;
        std::fs::File::open(data_dir)?.sync_all()
    };
    write().with_context(|| {
        format!(
            "cannot save the generated root credential in {}, no credential was created",
            path.display()
        )
    })?;
    Ok(path)
}

/// Deletes the file once its credential was replaced: nobody needs it any
/// more. Never fails the start.
async fn remove_stale_initial_credential(store: &dyn CredentialStore, data_dir: &Path) {
    let path = data_dir.join(INITIAL_CREDENTIAL_FILE);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "Cannot read the initial root credential file");
            return;
        }
    };
    let access_key = content.lines().find_map(|line| line.strip_prefix(ACCESS_KEY_LABEL));
    let in_use = match access_key {
        Some(key) => match store.get_credential(key).await {
            Ok(cred) => cred.is_some_and(|c| c.active),
            Err(e) => {
                tracing::warn!(error = %e, "Cannot check the initial root credential");
                return;
            }
        },
        None => false,
    };
    if in_use {
        tracing::warn!(
            path = %path.display(),
            "The initial root credential is still in its file: run `arca credential initial` to read and delete it"
        );
        return;
    }
    match std::fs::remove_file(&path) {
        Ok(()) => tracing::info!(path = %path.display(), "Deleted the file of a replaced root credential"),
        Err(e) => tracing::warn!(path = %path.display(), error = %e, "Cannot delete the file of a replaced root credential"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arca_storage::SqliteStore;

    async fn setup() -> (tempfile::TempDir, SqliteStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("arca.db")).await.unwrap();
        (dir, store)
    }

    fn file(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(INITIAL_CREDENTIAL_FILE)
    }

    #[tokio::test]
    async fn generated_credential_goes_to_a_private_file() {
        let (dir, store) = setup().await;
        ensure_root_credential_with(&store, dir.path(), None).await.unwrap();

        let creds = store.list_credentials().await.unwrap();
        assert_eq!(creds.len(), 1);
        assert_eq!(
            std::fs::read_to_string(file(&dir)).unwrap(),
            format!("Access Key: {}\nSecret Key: {}\n", creds[0].access_key_id, creds[0].secret_access_key)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file(&dir)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn credential_from_env_leaves_no_file() {
        let (dir, store) = setup().await;
        let env = Some(("AK".to_string(), "SK".to_string()));
        ensure_root_credential_with(&store, dir.path(), env).await.unwrap();
        assert_eq!(store.get_credential("AK").await.unwrap().unwrap().secret_access_key, "SK");
        assert!(!file(&dir).exists());
    }

    #[tokio::test]
    async fn unwritable_file_fails_the_start_and_creates_no_credential() {
        let (dir, store) = setup().await;
        // A directory in its place: works for root too, unlike permissions.
        std::fs::create_dir(file(&dir)).unwrap();
        let err = ensure_root_credential_with(&store, dir.path(), None).await.unwrap_err();
        assert!(err.to_string().contains("no credential was created"), "{err}");
        assert_eq!(store.count_active_credentials().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn file_of_an_interrupted_start_is_replaced() {
        let (dir, store) = setup().await;
        std::fs::write(file(&dir), "Access Key: OLD\nSecret Key: OLD\n").unwrap();
        ensure_root_credential_with(&store, dir.path(), None).await.unwrap();
        let cred = store.list_credentials().await.unwrap().remove(0);
        assert!(std::fs::read_to_string(file(&dir)).unwrap().contains(&cred.secret_access_key));
    }

    #[tokio::test]
    async fn file_survives_restarts_until_the_credential_is_replaced() {
        let (dir, store) = setup().await;
        ensure_root_credential_with(&store, dir.path(), None).await.unwrap();
        let first = store.list_credentials().await.unwrap().remove(0);

        ensure_root_credential_with(&store, dir.path(), None).await.unwrap();
        assert!(file(&dir).exists());

        store.put_credential(&generate_credential("new root", "root")).await.unwrap();
        store.delete_credential(&first.access_key_id).await.unwrap();
        ensure_root_credential_with(&store, dir.path(), None).await.unwrap();
        assert!(!file(&dir).exists());
        assert_eq!(store.list_credentials().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn initial_credential_is_shown_once() {
        let (dir, store) = setup().await;
        ensure_root_credential_with(&store, dir.path(), None).await.unwrap();
        let cred = store.list_credentials().await.unwrap().remove(0);

        let mut out = Vec::new();
        show_initial_credential(dir.path(), &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains(&cred.secret_access_key));
        assert!(!file(&dir).exists());

        let err = show_initial_credential(dir.path(), &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("already shown"), "{err}");
        // A later start neither recreates the file nor the credential.
        ensure_root_credential_with(&store, dir.path(), None).await.unwrap();
        assert!(!file(&dir).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("other");
        std::fs::write(&target, "private").unwrap();
        let links: [fn(&Path, &Path) -> std::io::Result<()>; 2] =
            [|t, l| std::os::unix::fs::symlink(t, l), |t, l| std::fs::hard_link(t, l)];
        for link in links {
            link(&target, &file(&dir)).unwrap();
            let mut out = Vec::new();
            let err = show_initial_credential(dir.path(), &mut out).unwrap_err();
            assert!(format!("{err:#}").contains("not a regular file"), "{err:#}");
            assert!(out.is_empty());
            std::fs::remove_file(file(&dir)).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "private");
    }

    #[tokio::test]
    async fn the_last_root_credential_cannot_be_removed() {
        let (_dir, store) = setup().await;
        let old = generate_credential("old", "root");
        store.put_credential(&old).await.unwrap();

        let err = remove_credential(&store, &store, &old.access_key_id).await.unwrap_err();
        assert!(err.to_string().contains("last active root credential"), "{err}");
        assert_eq!(store.count_active_credentials().await.unwrap(), 1);

        store.put_credential(&generate_credential("new", "root")).await.unwrap();
        assert!(remove_credential(&store, &store, &old.access_key_id).await.unwrap());
        assert!(!remove_credential(&store, &store, &old.access_key_id).await.unwrap());
    }

    #[tokio::test]
    async fn file_is_kept_when_the_output_fails() {
        struct Broken;
        impl std::io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (dir, store) = setup().await;
        ensure_root_credential_with(&store, dir.path(), None).await.unwrap();
        assert!(show_initial_credential(dir.path(), &mut Broken).is_err());
        assert!(file(&dir).exists());
    }
}
