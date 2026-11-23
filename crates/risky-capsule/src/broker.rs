//! Host-side model of egress authorization with credential injection.
//!
//! The host keeps secrets; a guest would hold only a [`SecretHandle`], an
//! index that carries no secret bytes. [`Broker::authorize`] checks an
//! egress request against a list of allowed endpoints (typically the
//! effective `Net` caps) and, if a handle is supplied, returns the
//! credential for the host's HTTP client to attach.
//!
//! This module is not connected to the runtime or the gateway; an embedder
//! must route guest network requests to it. Handles are sequential indices,
//! so they are guessable. What prevents misuse is that a secret is released
//! only for the host it is bound to, and a handle the broker did not issue is
//! denied.

use crate::NetSpec;

/// A reference to a secret registered with [`Broker::add_secret`]: the
/// index of the secret in its broker. Contains no secret material.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SecretHandle(u64);

impl SecretHandle {
    /// The index, for passing to a guest.
    #[must_use]
    pub fn id(self) -> u64 {
        self.0
    }

    /// A handle from an id received from a guest. The id is not validated
    /// here; [`Broker::authorize`] denies ids it did not issue.
    #[must_use]
    pub fn from_id(id: u64) -> Self {
        Self(id)
    }
}


/// An outbound request to authorize.
#[derive(Clone, Debug)]
pub struct EgressRequest {
    /// Target host name, compared as a string.
    pub host: String,
    /// Target port.
    pub port: u16,
    /// HTTP method. Not used by [`Broker::authorize`].
    pub method: String,
    /// Request path. Not used by [`Broker::authorize`].
    pub path: String,
}

/// The broker's decision on an egress request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EgressDecision {
    /// The request may proceed.
    Allow {
        /// `"Bearer <secret>"` for the host to send as the `Authorization`
        /// header, or `None` if no known handle was supplied. Do not expose
        /// it to the guest.
        auth: Option<String>,
    },
    /// The request is refused, with a human-readable reason.
    Deny(String),
}

fn net_allows(caps: &[NetSpec], host: &str, port: u16) -> bool {
    caps.iter()
        .any(|c| (c.host == "*" || c.host == host) && (c.port == 0 || c.port == port))
}

/// A table of secrets, each bound to one host name (or `"*"` for any host).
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

    /// Register `value` for requests to `host` (or any host, for `"*"`) and
    /// return its handle. `name` is a label that is stored but not used.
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

    /// Decide `req`.
    ///
    /// Denies unless some entry of `effective_net` matches `req.host` and
    /// `req.port` (`"*"` host and port 0 are wildcards). If `secret` is
    /// given, denies unless it refers to a secret registered with this
    /// broker that is bound to `req.host` or `"*"`, and otherwise returns the
    /// secret as a bearer token. With no `secret`, an allowed request carries
    /// no credential.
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
        let auth = match secret.map(|h| (h, self.resolve(h))) {
            Some((_, Some((_, value, bound_host))))
                if *bound_host == req.host || bound_host == "*" =>
            {
                Some(format!("Bearer {value}"))
            }
            Some((_, Some(_))) => {
                return EgressDecision::Deny("secret not bound to this host".into());
            }
            Some((h, None)) => {
                return EgressDecision::Deny(format!("unknown secret handle {}", h.id()));
            }
            None => None,
        };
        EgressDecision::Allow { auth }
    }
}

/// The `(key, value)` pairs of `obj` whose key is in `allowed`, in their
/// original order.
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
    fn unknown_handle_is_denied() {
        // Previously a handle the broker never issued was treated as "no
        // secret" and the request was allowed.
        let b = Broker::new();
        let forged = SecretHandle::from_id(7);
        assert!(matches!(
            b.authorize(&caps(), &req("api.github.com", 443), Some(forged)),
            EgressDecision::Deny(_)
        ));
        let mut issued = Broker::new();
        let h = issued.add_secret("tok", "v", "api.github.com");
        assert_eq!(
            issued.authorize(&caps(), &req("api.github.com", 443), Some(SecretHandle::from_id(h.id()))),
            EgressDecision::Allow { auth: Some("Bearer v".into()) }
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
