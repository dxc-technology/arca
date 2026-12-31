//! Credential generation utilities.

use crate::types::{Credential, User};
use rand::RngExt;

/// Characters used in access key IDs (uppercase ASCII + digits).
const KEY_CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Characters used in secret access keys (alphanumeric + special).
const SECRET_CHARSET: &[u8] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Length of generated access key IDs.
const ACCESS_KEY_LEN: usize = 20;

/// Length of generated secret access keys.
const SECRET_KEY_LEN: usize = 40;

/// What `cred` is the last one of, if losing it would lock everybody out:
/// `"last active root credential"` or `"last active credential"`.
///
/// Root is the only identity with implicit admin access, so the last active
/// credential of a root user must not be deleted or deactivated: the only way
/// in left would be a non-root user holding the right grants, which may not
/// exist.
pub fn lockout_reason(
    cred: &Credential,
    credentials: &[Credential],
    users: &[User],
) -> Option<&'static str> {
    if !cred.active {
        return None;
    }
    let is_root = |c: &Credential| users.iter().any(|u| u.is_root && u.user_id == c.user_id);
    let mut others = credentials
        .iter()
        .filter(|c| c.active && c.access_key_id != cred.access_key_id);
    if is_root(cred) {
        (!others.any(is_root)).then_some("last active root credential")
    } else {
        others.next().is_none().then_some("last active credential")
    }
}

/// Generates a random string of the given length from the given character set.
fn random_string(charset: &[u8], len: usize) -> String {
    let mut rng = rand::rng();
    (0..len)
        .map(|_| {
            let idx = rng.random_range(0..charset.len());
            charset[idx] as char
        })
        .collect()
}

/// Generates a new credential with random access key and secret key.
///
/// Credentials carry no privileges of their own: what the holder may do is
/// decided by `user_id` (root has implicit full access, other users are
/// authorized through their grants).
pub fn generate_credential(description: &str, user_id: &str) -> Credential {
    Credential {
        access_key_id: random_string(KEY_CHARSET, ACCESS_KEY_LEN),
        secret_access_key: random_string(SECRET_CHARSET, SECRET_KEY_LEN),
        description: description.to_string(),
        created_at: chrono::Utc::now(),
        active: true,
        user_id: user_id.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_key_length() {
        let cred = generate_credential("test", "root");
        assert_eq!(cred.access_key_id.len(), ACCESS_KEY_LEN);
    }

    #[test]
    fn secret_key_length() {
        let cred = generate_credential("test", "root");
        assert_eq!(cred.secret_access_key.len(), SECRET_KEY_LEN);
    }

    #[test]
    fn access_key_valid_charset() {
        let cred = generate_credential("test", "root");
        assert!(cred
            .access_key_id
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()));
    }

    #[test]
    fn credential_fields_set() {
        let cred = generate_credential("my description", "root");
        assert_eq!(cred.description, "my description");
        assert!(cred.active);
        let elapsed = chrono::Utc::now() - cred.created_at;
        assert!(elapsed.num_seconds() < 2);
    }

    #[test]
    fn credential_is_bound_to_its_user() {
        // Privileges follow the user, so the owning user_id is the only
        // authorization-relevant field the generator sets.
        let cred = generate_credential("for alice", "alice");
        assert_eq!(cred.user_id, "alice");
    }

    #[test]
    fn lockout_reason_protects_the_last_credentials() {
        let user = |id: &str, is_root| User {
            user_id: id.to_string(),
            username: id.to_string(),
            description: String::new(),
            is_root,
            created_at: chrono::Utc::now(),
        };
        let users = [user("root", true), user("alice", false)];
        let root = generate_credential("", "root");
        let root2 = generate_credential("", "root");
        let alice = generate_credential("", "alice");
        let mut inactive = generate_credential("", "root");
        inactive.active = false;
        let reason = |cred: &Credential, all: &[&Credential]| {
            let all: Vec<Credential> = all.iter().map(|c| (*c).clone()).collect();
            lockout_reason(cred, &all, &users)
        };

        let last_root = Some("last active root credential");
        assert_eq!(reason(&root, &[&root]), last_root);
        assert_eq!(reason(&root, &[&root, &alice, &inactive]), last_root);
        assert_eq!(reason(&root, &[&root, &root2]), None);
        assert_eq!(reason(&alice, &[&root, &alice]), None);
        assert_eq!(reason(&alice, &[&alice, &inactive]), Some("last active credential"));
        assert_eq!(reason(&inactive, &[&root, &inactive]), None);
    }

    #[test]
    fn generated_credentials_are_unique() {
        let cred1 = generate_credential("test", "root");
        let cred2 = generate_credential("test", "root");
        assert_ne!(cred1.access_key_id, cred2.access_key_id);
        assert_ne!(cred1.secret_access_key, cred2.secret_access_key);
    }
}
