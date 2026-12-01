//! Default-off native broker redemption and receipt verification.
//! No route registration or production origin/key/transport selection.
use super::people_browser_proof::{Matched, Pending};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;
use std::time::{Duration, Instant};
use uuid::Uuid;

const DOMAIN: &[u8] = b"knap.people.native-receipt.v1\0";
const PATH: &str = "/api/people/device/completion/redeem";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unavailable;

#[derive(Clone)]
pub(crate) struct Pin {
    // Provision as a native build/runtime trust boundary, never WebView data.
    pub origin: &'static str,
    pub key_id: &'static str,
    pub key: [u8; 32],
}

#[derive(Clone)]
pub(crate) struct Binding {
    pub owner: Uuid,
    pub installation: Uuid,
    pub runtime: Uuid,
    pub incarnation: Uuid,
    pub pairing: Uuid,
    pub expected_epoch: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    kid: String,
    payload: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    issuer: String,
    audience: String,
    purpose: String,
    owner: Uuid,
    installation: Uuid,
    runtime: Uuid,
    incarnation: Uuid,
    pairing: Uuid,
    epoch: u64,
    issued_at: u64,
    expires_at: u64,
}

pub(crate) struct RawResponse {
    pub final_url: String,
    pub redirects: u8,
    pub status: u16,
    pub body: Vec<u8>,
}

pub(crate) struct VerifiedReceipt<Stamp> {
    stamp: Stamp,
    owner: Uuid,
    epoch: u64,
    expires_at: u64,
    native_deadline: Instant,
}
impl<Stamp> VerifiedReceipt<Stamp> {
    pub(crate) fn at_validity<T>(&self, now: u64, f: impl FnOnce(&Stamp, Uuid, u64) -> T)
        -> Result<T, Unavailable>
    {
        if now >= self.expires_at || Instant::now() >= self.native_deadline {
            return Err(Unavailable);
        }
        Ok(f(&self.stamp, self.owner, self.epoch))
    }
    pub(crate) fn checked(&self, now: u64, current: impl FnOnce(&Stamp) -> bool)
        -> Result<(Uuid, u64), Unavailable>
    {
        if now >= self.expires_at || Instant::now() >= self.native_deadline || !current(&self.stamp) {
            return Err(Unavailable);
        }
        Ok((self.owner, self.epoch))
    }
}

pub(crate) struct Bridge<Stamp> {
    pin: Pin,
    binding: Binding,
    proof: Pending<Stamp>,
}
impl<Stamp> Bridge<Stamp> {
    pub(crate) fn begin(pin: Option<Pin>, binding: Binding, stamp: Stamp, now: Instant)
        -> Result<Self, Unavailable>
    {
        let pin = pin.ok_or(Unavailable)?;
        // Static allowlisted exact canonical origin only. No path/query,
        // redirect, alternate port, or credential-bearing URL is generated.
        let host = pin.origin.strip_prefix("https://").ok_or(Unavailable)?;
        if host.len() > 253 || host.split('.').count() < 2
            || host.split('.').any(|part| part.is_empty()
                || part.starts_with('-') || part.ends_with('-')
                || !part.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c==b'-'))
            || pin.key_id.is_empty() || pin.key_id.len() > 64
            || pin.key == [0; 32]
            || [binding.owner,binding.installation,binding.runtime,binding.incarnation,binding.pairing]
                .iter().any(Uuid::is_nil)
        {
            return Err(Unavailable);
        }
        let proof=Pending::begin(stamp,now).map_err(|_|Unavailable)?;
        Ok(Self{pin,binding,proof})
    }

    pub(crate) fn browser_parameters(&self) -> super::people_browser_proof::PublicSetup<'_> {
        self.proof.public_setup()
    }

    /// The injected native sender must use HTTPS certificate verification and
    /// no redirects, absolute request deadline and a ≤4 KiB response cap.
    /// It sends the redemption only with a separate authenticated native
    /// transport channel, never a renderer/legacy bearer. Only test transport
    /// is supplied here. No commitment occurs before the second fence check.
    pub(crate) async fn redeem<S, F, C>(
        self, state: &str, code: String, native_now: Instant,
        current: C, clock: impl Fn() -> u64, send: S,
    ) -> Result<VerifiedReceipt<Stamp>, Unavailable>
    where S: FnOnce(String, Matched<Stamp>) -> F,
          F: std::future::Future<Output=Result<(RawResponse, Stamp), Unavailable>>,
          C: Fn(&Stamp) -> bool,
          Stamp: Eq + Clone,
    {
        let request = self.proof.matched(state,code,native_now,&current).map_err(|_|Unavailable)?;
        let expected_stamp=request.stamp.clone();
        let endpoint=format!("{}{}",self.pin.origin,PATH);
        let first=clock();
        let (raw, stamp)=tokio::time::timeout(Duration::from_secs(15),send(endpoint.clone(), request))
            .await.map_err(|_|Unavailable)??;
        let now=clock();
        if now<first || now-first>30 || stamp!=expected_stamp || !current(&stamp)
            || raw.status!=200 || raw.redirects!=0 || raw.final_url!=endpoint || raw.body.len()>4096
        {
            return Err(Unavailable);
        }
        let envelope: Envelope=serde_json::from_slice(&raw.body).map_err(|_|Unavailable)?;
        if envelope.kid!=self.pin.key_id { return Err(Unavailable); }
        let data=URL_SAFE_NO_PAD.decode(envelope.payload).map_err(|_|Unavailable)?;
        let signature=URL_SAFE_NO_PAD.decode(envelope.signature).map_err(|_|Unavailable)?;
        let mut signed=DOMAIN.to_vec();
        signed.extend_from_slice(&data);
        UnparsedPublicKey::new(&ED25519,self.pin.key).verify(&signed,&signature).map_err(|_|Unavailable)?;
        let claims: Claims=serde_json::from_slice(&data).map_err(|_|Unavailable)?;
        let b=self.binding;
        if claims.issuer!=self.pin.origin || claims.audience!="knap-desktop-people"
            || claims.purpose!="people-native-completion"
            || (claims.owner,claims.installation,claims.runtime,claims.incarnation,claims.pairing)
              != (b.owner,b.installation,b.runtime,b.incarnation,b.pairing)
            || Some(claims.epoch)!=b.expected_epoch.checked_add(1)
            || claims.issued_at>now || now-claims.issued_at>30 || now>=claims.expires_at
            || claims.expires_at-claims.issued_at>120 || !current(&stamp)
        {
            return Err(Unavailable);
        }
        let native_deadline=Instant::now().checked_add(Duration::from_secs(claims.expires_at-now)).ok_or(Unavailable)?;
        Ok(VerifiedReceipt{stamp,owner:claims.owner,epoch:claims.epoch,expires_at:claims.expires_at,native_deadline})
    }
}
