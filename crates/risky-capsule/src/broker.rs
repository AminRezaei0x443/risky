//! M32 — credential & resource broker (handles, not secrets).
//!
//! The host owns secrets and the network; the guest gets **unforgeable
//! handles**. A [`SecretHandle`] is an opaque `u64` — it carries no secret
//! bytes, so the raw token never enters the guest address space. The
//! [`Broker`] authorizes each egress request against the capsule's *effective*
//! `Net` caps (M30) and injects the credential host-side, closing the
//! "valid token, wrong endpoint" gap that pure sandboxing leaves open.

use crate::NetSpec;

/// An opaque reference to a host-held secret. Contains no secret material; the
/// guest may hold and pass it, but only the [`Broker`] can resolve it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SecretHandle(u64);

impl SecretHandle {
    /// The opaque id the guest sees.
    #[must_use]
    pub fn id(self) -> u64 {
        self.0
    }
}

/// A guest egress attempt, as seen at the mediated boundary.
#[derive(Clone, Debug)]
pub struct EgressRequest {
    /// Target host name.
    pub host: String,
    /// Target port.
    pub port: u16,
    /// HTTP method (`GET`, `POST`, …).
    pub method: String,
    /// Request path.
    pub path: String,
}

/// The broker's decision on an egress request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EgressDecision {
    /// Allowed; `auth` is the header the host injects (never shown to the guest).
    Allow {
        /// `Authorization` header value, host-side only. `None` if no secret.
        auth: Option<String>,
    },
    /// Denied, with a reason.
    Deny(String),
}

fn net_allows(caps: &[NetSpec], host: &str, port: u16) -> bool {
    caps.iter()
        .any(|c| (c.host == "*" || c.host == host) && (c.port == 0 || c.port == port))
}

/// Host-side owner of secrets and egress mediation.
#[derive(Default)]
pub struct Broker {
    // (name, value, host-for-injection). Never exposed to the guest.
    secrets: Vec<(String, String, String)>,
}

impl Broker {
    /// A broker with no secrets.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a secret usable when dialing `host`, returning the opaque handle
    /// the guest will hold.
    pub fn add_secret(
        &mut self,
        name: impl Into<String>,
        value: impl Into<String>,
        host: impl Into<String>,
    ) -> SecretHandle {
        let id = self.secrets.len() as u64;
        self.secrets.push((name.into(), value.into(), host.into()));
        SecretHandle(id)
    }

    fn resolve(&self, h: SecretHandle) -> Option<&(String, String, String)> {
        self.secrets.get(h.0 as usize)
    }

    /// Authorize an egress request against the capsule's *effective* `Net` caps
    /// and, if a handle is supplied and its bound host matches, inject the
    /// credential host-side. The returned `auth` string is for the host's HTTP
    /// client only — it is never returned to the guest.
    #[must_use]
    pub fn authorize(
        &self,
        effective_net: &[NetSpec],
        req: &EgressRequest,
        secret: Option<SecretHandle>,
    ) -> EgressDecision {
        if !net_allows(effective_net, &req.host, req.port) {
            return EgressDecision::Deny(format!(
                "egress to {}:{} not in effective Net caps",
                req.host, req.port
            ));
        }
        let auth = match secret.and_then(|h| self.resolve(h)) {
            Some((_, value, bound_host)) if *bound_host == req.host || bound_host == "*" => {
                Some(format!("Bearer {value}"))
            }
            Some(_) => {
                return EgressDecision::Deny("secret not bound to this host".into());
            }
            None => None,
        };
        EgressDecision::Allow { auth }
    }
}

/// A response-field allowlist filter. The host drops any top-level key the
/// capsule is not permitted to observe before handing the response back.
#[must_use]
pub fn filter_response_fields(obj: &[(String, String)], allowed: &[&str]) -> Vec<(String, String)> {
    obj.iter()
        .filter(|(k, _)| allowed.contains(&k.as_str()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> Vec<NetSpec> {
        vec![NetSpec { host: "api.github.com".into(), port: 443 }]
    }
    fn req(host: &str, port: u16) -> EgressRequest {
        EgressRequest { host: host.into(), port, method: "GET".into(), path: "/".into() }
    }

    #[test]
    fn handle_carries_no_secret() {
        let mut b = Broker::new();
        let h = b.add_secret("github.readonly", "ghp_supersecret", "api.github.com");
        // The guest-visible handle is just an id — no secret bytes anywhere in it.
        assert_eq!(h.id(), 0);
        // The secret is only reachable via the host-side broker.
        let dec = b.authorize(&caps(), &req("api.github.com", 443), Some(h));
        assert_eq!(dec, EgressDecision::Allow { auth: Some("Bearer ghp_supersecret".into()) });
    }

    #[test]
    fn egress_outside_caps_denied() {
        let b = Broker::new();
        assert!(matches!(
            b.authorize(&caps(), &req("evil.example", 443), None),
            EgressDecision::Deny(_)
        ));
    }

    #[test]
    fn egress_within_caps_no_secret_allows() {
        let b = Broker::new();
        assert_eq!(
            b.authorize(&caps(), &req("api.github.com", 443), None),
            EgressDecision::Allow { auth: None }
        );
    }

    #[test]
    fn secret_not_bound_to_host_denied() {
        let mut b = Broker::new();
        let h = b.add_secret("tok", "v", "other.host");
        // Even though the *endpoint* is allowed, the secret is bound elsewhere.
        assert!(matches!(
            b.authorize(&caps(), &req("api.github.com", 443), Some(h)),
            EgressDecision::Deny(_)
        ));
    }

    #[test]
    fn response_filter_drops_disallowed_fields() {
        let obj = vec![
            ("login".to_string(), "octocat".to_string()),
            ("email".to_string(), "secret@x".to_string()),
        ];
        let out = filter_response_fields(&obj, &["login"]);
        assert_eq!(out, vec![("login".to_string(), "octocat".to_string())]);
    }
}
