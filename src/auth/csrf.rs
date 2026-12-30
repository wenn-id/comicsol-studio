//! Signed double-submit CSRF tokens persisted across restarts via `studio.sqlite3`.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::database::Store;
use crate::error::StudioError;

type HmacSha256 = Hmac<Sha256>;

pub const CSRF_COOKIE: &str = "comicsol_studio_csrf";
pub const CSRF_HEADER: &str = "x-csrf-token";

#[derive(Clone)]
pub struct CsrfTokens {
    secret: Vec<u8>,
}

impl CsrfTokens {
    pub fn from_store(store: &Store) -> Result<Self, StudioError> {
        let mut fresh = [0u8; 32];
        OsRng.fill_bytes(&mut fresh);
        let stored = store.set_meta_once("csrf_secret", &hex::encode(fresh))?;
        let secret = hex::decode(stored.trim())
            .map_err(|_| StudioError::internal("corrupt csrf_secret in Studio database"))?;
        Ok(Self { secret })
    }

    pub fn issue(&self) -> String {
        let mut bytes = [0u8; 24];
        OsRng.fill_bytes(&mut bytes);
        let nonce = URL_SAFE_NO_PAD.encode(bytes);
        let sig = self.sign(&nonce);
        format!("{nonce}.{sig}")
    }

    pub fn valid(&self, token: &str) -> bool {
        if token.len() > 256 {
            return false;
        }
        let Some((nonce, signature)) = token.split_once('.') else {
            return false;
        };
        if nonce.is_empty() {
            return false;
        }
        let expected = self.sign(nonce);
        signature.as_bytes().ct_eq(expected.as_bytes()).into()
    }

    fn sign(&self, nonce: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.secret).expect("HMAC accepts any key size");
        mac.update(nonce.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }
}
