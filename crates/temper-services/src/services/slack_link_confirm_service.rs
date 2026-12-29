//! What a Slack link holds between its confirmation page and the person's answer.
//!
//! The callback has to finish the sign-in before it can say which profile would be connected, so by
//! the time the page renders it holds the tokens the link will store. They travel in the page: a
//! [`PendingLink`] is sealed under the vault key into one opaque string, the page carries it as a
//! hidden form field, and the answer brings it back.
//!
//! **Why in the page and not in a row.** A link nobody confirms leaves no credential at rest and
//! nothing to sweep, and no column has to hold one. The database never sees these tokens, and
//! neither does the URL.
//!
//! **What the sealed string proves.** Only the browser that was shown the page has it. The callback
//! URL and its `state` open an intent once (`slack_link_service::consume_intent`), so knowing either
//! afterwards does not get another copy, and the string cannot be made without the vault key. It is
//! not itself single-use: that is the intent row, which the answer deletes
//! (`slack_link_service::settle_intent`).

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use super::grant_crypto::{VaultKey, NONCE_LEN};
use super::slack_grant_vault_service::DEFAULT_AT_TTL_SECS;

/// Associated data for the seal. The vault's own ciphertexts are bound to `<principal>\0<field>`
/// and every principal starts with `slack:`, so neither kind opens as the other.
const SEAL_CONTEXT: &[u8] = b"temper-slack-link-confirm/v1";

/// A finished sign-in waiting for its answer.
///
/// No `Debug`: it carries the refresh and access tokens.
#[derive(Serialize, Deserialize)]
pub struct PendingLink {
    /// The intent this sign-in opened. It names the Slack principal, which is read from the row.
    pub state_nonce: String,
    pub access_token: String,
    /// `None` when the IdP returned none; the link then refuses to complete.
    pub refresh_token: Option<String>,
    /// The exchange's `expires_in`, counted from `obtained_at`.
    pub access_ttl_secs: Option<u64>,
    /// When the exchange answered, in epoch seconds.
    pub obtained_at: i64,
}

impl PendingLink {
    /// Seal for the page. URL-safe base64, so it needs no escaping in the form or its body.
    pub fn seal(&self, key: &VaultKey) -> String {
        let plaintext = serde_json::to_vec(self).expect("strings and integers serialize");
        let (nonce, ciphertext) = key.encrypt(&plaintext, SEAL_CONTEXT);
        URL_SAFE_NO_PAD.encode([nonce.as_slice(), &ciphertext].concat())
    }

    /// Open what a form brought back. `None` for anything this instance did not seal.
    pub fn open(key: &VaultKey, sealed: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(sealed).ok()?;
        let (nonce, ciphertext) = bytes.split_at_checked(NONCE_LEN)?;
        let plaintext = key.decrypt(nonce, ciphertext, SEAL_CONTEXT).ok()?;
        serde_json::from_slice(&plaintext).ok()
    }

    /// The access token's lifetime counted from `now`, which is what the vault stores against. The
    /// page may have been open for minutes, and a cached token must not outlive the real one.
    pub fn remaining_access_ttl(&self, now: i64) -> u64 {
        let waited = u64::try_from(now.saturating_sub(self.obtained_at)).unwrap_or(0);
        self.access_ttl_secs
            .unwrap_or(DEFAULT_AT_TTL_SECS)
            .saturating_sub(waited)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;

    fn key(byte: u8) -> VaultKey {
        VaultKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
    }

    fn pending(access_ttl_secs: Option<u64>) -> PendingLink {
        PendingLink {
            state_nonce: "01a0".to_string(),
            access_token: "an-access-token".to_string(),
            refresh_token: Some("a-refresh-token".to_string()),
            access_ttl_secs,
            obtained_at: 1_000,
        }
    }

    #[test]
    fn a_sealed_link_opens_to_what_was_sealed() {
        let sealed = pending(Some(60)).seal(&key(7));
        let opened = PendingLink::open(&key(7), &sealed).expect("opens");
        assert_eq!(opened.state_nonce, "01a0");
        assert_eq!(opened.access_token, "an-access-token");
        assert_eq!(opened.refresh_token.as_deref(), Some("a-refresh-token"));
        assert_eq!(opened.access_ttl_secs, Some(60));
        assert_eq!(opened.obtained_at, 1_000);
    }

    /// The page is the only place these tokens wait, so nothing readable may be in it.
    #[test]
    fn a_sealed_link_shows_no_token() {
        let sealed = pending(None).seal(&key(7));
        let bytes = URL_SAFE_NO_PAD.decode(&sealed).expect("base64url");
        for secret in ["an-access-token", "a-refresh-token"] {
            assert!(!sealed.contains(secret));
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
    }

    #[test]
    fn nothing_but_this_instances_own_seal_opens() {
        let sealed = pending(None).seal(&key(7));
        assert!(PendingLink::open(&key(9), &sealed).is_none(), "another key");
        let mut bytes = URL_SAFE_NO_PAD.decode(&sealed).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        assert!(PendingLink::open(&key(7), &URL_SAFE_NO_PAD.encode(&bytes)).is_none());
        // A vault ciphertext: the same key, a different context.
        let (nonce, ct) = key(7).encrypt(
            &serde_json::to_vec(&pending(None)).unwrap(),
            b"slack:T1:U1\0rt",
        );
        let transplanted = URL_SAFE_NO_PAD.encode([nonce.as_slice(), &ct].concat());
        assert!(PendingLink::open(&key(7), &transplanted).is_none());
        for junk in ["", "AAAA", "not base64!"] {
            assert!(PendingLink::open(&key(7), junk).is_none(), "{junk}");
        }
    }

    #[test]
    fn time_spent_on_the_page_comes_off_the_access_tokens_lifetime() {
        assert_eq!(pending(Some(900)).remaining_access_ttl(1_300), 600);
        assert_eq!(pending(Some(100)).remaining_access_ttl(1_300), 0);
        assert_eq!(
            pending(None).remaining_access_ttl(1_300),
            DEFAULT_AT_TTL_SECS - 300
        );
        assert_eq!(
            pending(Some(900)).remaining_access_ttl(0),
            900,
            "clock step"
        );
    }
}
