use std::time::{Duration, SystemTime, UNIX_EPOCH};

use atellar_api::v1::SubjectType;
use aws_lc_rs::{digest, hmac};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD as BASE64;
use serde::{Deserialize, Serialize};
use tokio::time::sleep;

use crate::Error;

/// The lifetime of every API key and token; holders renew at a third of it.
pub const KEY_TTL: Duration = Duration::from_secs(30 * 24 * 3600);

const RENEW_AFTER: Duration = Duration::from_secs(KEY_TTL.as_secs() / 3);
/// How often the age of a key is checked; the clock may jump.
const CHECK_EVERY: Duration = Duration::from_secs(3600);
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// How long a workload token stays the same, in seconds; it is valid for two
/// periods, so the current one is always valid for at least one.
const WORKLOAD_PERIOD: i64 = 90 * 24 * 3600;

/// The same for the credential of a user's container.
const IDENTITY_PERIOD: i64 = 3600;

/// Periods are counted from January 1 of year 1, this many seconds before the
/// Unix epoch.
const PERIOD_ORIGIN: i64 = 62_135_596_800;

const PREFIX: &str = "atl.";

/// A random 256-bit secret as hex.
pub fn new_secret() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

/// The stored form of a secret.
pub fn hash(secret: &str) -> String {
    hex::encode(digest::digest(&digest::SHA256, secret.as_bytes()))
}

/// Calls `renew` whenever a key gets old, until dropped, and again a minute
/// after it failed. `renewed` is when the key was made at the latest.
pub async fn keep_renewed<Fut>(mut renewed: SystemTime, mut renew: impl FnMut() -> Fut) -> !
where
    Fut: Future<Output = anyhow::Result<()>>,
{
    loop {
        let left = RENEW_AFTER.saturating_sub(renewed.elapsed().unwrap_or_default());
        if !left.is_zero() {
            sleep(left.min(CHECK_EVERY)).await;
            continue;
        }
        match renew().await {
            Ok(()) => {
                renewed = SystemTime::now();
                tracing::info!("api key renewed");
            }
            Err(e) => {
                tracing::warn!("renew api key: {e:#}");
                sleep(RETRY_AFTER).await;
            }
        }
    }
}

/// Compares secrets without leaking through timing how much of them matches:
/// the time depends only on their hashes, which a caller cannot steer.
pub fn equal(a: &str, b: &str) -> bool {
    hash(a) == hash(b)
}

/// The contents of a signed token.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Claims {
    /// A [`SubjectType`].
    #[serde(rename = "t")]
    pub ty: i32,
    #[serde(rename = "n")]
    pub name: String,
    #[serde(rename = "c")]
    pub cluster: String,
    /// Unix seconds.
    #[serde(rename = "e")]
    pub expires: i64,
    #[serde(rename = "r", skip_serializing_if = "String::is_empty")]
    nonce: String,
}

/// A token `atl.<payload>.<mac>` valid for [`KEY_TTL`].
pub fn sign(key: &[u8], ty: SubjectType, name: &str, cluster: &str, now: SystemTime) -> String {
    encode(
        key,
        &Claims {
            ty: ty as i32,
            name: name.into(),
            cluster: cluster.into(),
            expires: unix(now) + KEY_TTL.as_secs() as i64,
            nonce: hex::encode(rand::random::<[u8; 8]>()),
        },
    )
}

/// The token of a system workload. It is the same during a whole period, so
/// the Manager can put it into container specs without changing them (and
/// recreating the containers) on every restart.
pub fn workload_token(key: &[u8], name: &str, cluster: &str, now: SystemTime) -> String {
    periodic_token(key, name, cluster, WORKLOAD_PERIOD, now)
}

/// The credential of the containers of the workload `<kind>/<name>` in
/// `namespace`, for the Hub API. It changes every hour and is valid for at
/// least one more; its name cannot be one of a system workload.
pub fn identity_token(key: &[u8], namespace: &str, workload: &str, cluster: &str, now: SystemTime) -> String {
    periodic_token(key, &format!("{namespace}/{workload}"), cluster, IDENTITY_PERIOD, now)
}

fn periodic_token(key: &[u8], name: &str, cluster: &str, period: i64, now: SystemTime) -> String {
    let now = unix(now);
    let start = now - (now + PERIOD_ORIGIN).rem_euclid(period);
    encode(
        key,
        &Claims {
            ty: SubjectType::Workload as i32,
            name: name.into(),
            cluster: cluster.into(),
            expires: start + 2 * period,
            nonce: String::new(),
        },
    )
}

/// The cluster a signed token names, before anything about it is checked.
pub fn claimed_cluster(token: &str) -> Option<String> {
    let (payload, _) = token.strip_prefix(PREFIX)?.split_once('.')?;
    Some(claims(payload)?.cluster)
}

/// Tells values apart without telling anything about them to those who do not
/// know the key.
pub fn fingerprint(key: &[u8], values: &[u8]) -> String {
    hex::encode(&hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), values).as_ref()[..5])
}

/// Checks a token's signature and expiry.
pub fn verify(key: &[u8], token: &str, now: SystemTime) -> Result<Claims, Error> {
    let claims = decode(key, token).ok_or(Error::Invalid)?;
    if unix(now) >= claims.expires {
        return Err(Error::Invalid);
    }
    Ok(claims)
}

/// Whether a credential is a signed token rather than a random key.
pub fn is_signed(credential: &str) -> bool {
    credential.starts_with(PREFIX)
}

fn encode(key: &[u8], claims: &Claims) -> String {
    let payload = BASE64.encode(serde_json::to_vec(claims).expect("claims are plain data"));
    let mac = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), payload.as_bytes());
    format!("{PREFIX}{payload}.{}", BASE64.encode(mac))
}

fn decode(key: &[u8], token: &str) -> Option<Claims> {
    let (payload, mac) = token.strip_prefix(PREFIX)?.split_once('.')?;
    let mac = BASE64.decode(mac).ok()?;
    hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, key), payload.as_bytes(), &mac).ok()?;
    claims(payload)
}

fn claims(payload: &str) -> Option<Claims> {
    serde_json::from_slice(&BASE64.decode(payload).ok()?).ok()
}

fn unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 3600);

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn signed_tokens() {
        let now = at(1_700_000_000);
        let token = sign(b"k1", SubjectType::Node, "n1", "eu", now);
        let tampered = format!("{}AA", &token[..token.len() - 2]);
        for (name, key, token, at, ok) in [
            ("valid", "k1", token.as_str(), now, true),
            ("last second", "k1", &token, now + KEY_TTL - Duration::from_secs(1), true),
            ("wrong key", "k2", &token, now, false),
            ("expired", "k1", &token, now + KEY_TTL, false),
            ("tampered", "k1", &tampered, now, false),
            ("not signed", "k1", &new_secret(), now, false),
            ("garbage", "k1", "atl.x", now, false),
        ] {
            let claims = verify(key.as_bytes(), token, at);
            assert_eq!(claims.is_ok(), ok, "{name}: {claims:?}");
            if let Ok(c) = claims {
                assert_eq!((c.ty, c.name.as_str(), c.cluster.as_str()), (SubjectType::Node as i32, "n1", "eu"));
            }
        }
        assert!(is_signed(&token) && !is_signed(&new_secret()));
    }

    #[test]
    fn workload_tokens_are_stable_for_a_period() {
        let now = at(1_700_000_000);
        let token = workload_token(b"k1", "dns", "eu", now);
        assert_eq!(token, workload_token(b"k1", "dns", "eu", now + Duration::from_secs(3600)));
        let claims = verify(b"k1", &token, now + 90 * DAY).unwrap();
        assert_eq!((claims.ty, claims.name.as_str()), (SubjectType::Workload as i32, "dns"));
    }

    #[test]
    fn identity_tokens_are_short_lived() {
        let now = at(1_700_000_000);
        let token = identity_token(b"k1", "shop", "deployment/op", "eu", now);
        assert_eq!(claimed_cluster(&token).as_deref(), Some("eu"));
        assert_eq!(verify(b"k1", &token, now + Duration::from_secs(3600)).unwrap().name, "shop/deployment/op");
        assert!(verify(b"k1", &token, now + Duration::from_secs(7200)).is_err());
        assert_ne!(token, identity_token(b"k1", "shop", "deployment/op", "eu", now + Duration::from_secs(3600)));
    }

    // Made by the Go implementation.
    const WORKLOAD: &str =
        "atl.eyJ0Ijo1LCJuIjoiZG5zIiwiYyI6ImV1IiwiZSI6MTcxMzEzOTIwMH0.Vqq0TiWLdf_vujSchUgy3IPQ-_DnmM6jkaYRACLh0ug";
    const NODE: &str = "atl.eyJ0Ijo0LCJuIjoibjEiLCJjIjoiZXUiLCJlIjoxNzAyNTkyMDAwLCJyIjoiYjg0ZjRkZTZkNzM3ZDZiNCJ9.JoFYpScLHnWxOH7S5AyP5kEHfTmM_nwCyzmfExGPfJM";

    /// The format is fixed; a different token would recreate every
    /// system container of an upgraded cluster.
    #[test]
    fn known_values() {
        assert_eq!(workload_token(b"k1", "dns", "eu", at(1_700_000_000)), WORKLOAD);
        assert!(verify(b"k1", NODE, at(1_700_000_000)).is_ok());
        assert_eq!(hash("secret"), "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b");
    }

    #[test]
    fn secrets() {
        assert_eq!(new_secret().len(), 64);
        assert_ne!(new_secret(), new_secret());
        assert!(equal("a", "a") && !equal("a", "b") && !equal("a", "aa"));
    }

    #[tokio::test(start_paused = true)]
    async fn renews_old_keys() {
        const HOUR: Duration = Duration::from_secs(3600);
        for (name, age, failures, within, calls) in [
            ("new key", 0, 0, 100 * HOUR, 0),
            ("almost due", 9 * 24, 0, HOUR, 0),
            ("due", 10 * 24, 0, 100 * HOUR, 1),
            ("retried after a failure", 11 * 24, 2, 100 * HOUR, 3),
            ("not retried at once", 11 * 24, 2, Duration::from_secs(59), 1),
        ] {
            let mut called = 0;
            let renew = || {
                called += 1;
                let failed = called <= failures;
                async move { if failed { Err(anyhow::anyhow!("no leader")) } else { Ok(()) } }
            };
            // The paused clock moves only the sleeps, not the age of the key.
            let renewed = SystemTime::now() - age * HOUR;
            tokio::time::timeout(within, keep_renewed(renewed, renew)).await.unwrap_err();
            assert_eq!(called, calls, "{name}");
        }
    }
}
