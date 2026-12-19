//! A host's identity: its name lowercased, first label only. `DM6` and
//! `dm6.example.ts.net` are the host `dm6`.
//!
//! Every comparison of host names goes through `Host`, so a name recorded
//! before names were normalised, or a table written with a domain, still
//! matches. New records store the normal form. The invariant this rests on,
//! stated in `docs/config.md`: machines that share a global config or a data
//! directory differ in their first label. A replacement machine that takes
//! over a retired one's short name is meant to be the same host.
//!
//! The audit directory is the one place the kernel's own spelling is kept
//! (`raw`): it is a storage address that existing logs already live under,
//! not an identity anything compares.

/// A normalised host name. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Host(String);

impl Host {
    /// `name` in normal form: lowercase, up to its first dot.
    pub fn new(name: &str) -> Self {
        let first = name.split('.').next().unwrap_or_default();
        Self(first.to_lowercase())
    }

    /// This machine.
    pub fn this() -> Self {
        Self::new(&raw())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `-H`'s operand names this machine, so the command runs here
    /// as if `-H` were absent. Identity is by name, not by where ssh would
    /// land. A `user@` destination, an address, or a numeric first label
    /// (which ssh may read as a legacy IPv4 spelling such as `127.1`) is
    /// never this host.
    pub fn selects_this(operand: &str) -> bool {
        if !is_name(operand) || operand.parse::<std::net::IpAddr>().is_ok() {
            return false;
        }
        let host = Self::new(operand);
        let numeric = host.0.chars().all(|c| c.is_ascii_digit()) || host.0.starts_with("0x");
        !numeric && host == Self::this()
    }
}

impl std::fmt::Display for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether `name` is spelled as a host name: ASCII letters, digits, `-` and
/// `.`, starting with a letter or digit. A `[_hosts]` key must be one, and
/// only one can select this host for `-H`, so a malformed ssh destination
/// never runs here instead of being refused by ssh.
pub fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// The kernel's host name as it is, for the audit directory only.
pub fn raw() -> String {
    gethostname::gethostname().to_string_lossy().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_its_first_label_lowercased() {
        assert_eq!(Host::new("Bygg.Example.ts.net").as_str(), "bygg");
        assert_eq!(Host::new("DM6"), Host::new("dm6.lab"));
        assert_eq!(Host::new("").as_str(), "");
    }

    #[test]
    fn only_a_plain_name_can_select_this_host() {
        let me = Host::this();
        let name = me.as_str();
        if name.is_empty() || name.chars().all(|c| c.is_ascii_digit()) {
            return;
        }
        assert!(Host::selects_this(name));
        assert!(Host::selects_this(&name.to_uppercase()));
        assert!(Host::selects_this(&format!("{name}.example.ts.net")));
        assert!(!Host::selects_this(&format!("folk@{name}")));
        assert!(!Host::selects_this(&format!("not-{name}")));
        assert!(!Host::selects_this(&format!("{name}.bad host")));
        assert!(!Host::selects_this(&format!("{name}.x\"y")));
        for addr in [
            "127.0.0.1",
            "127.1",
            "::1",
            "[::1]",
            "fe80::1%eth0",
            "123",
            "0x7f.1",
        ] {
            assert!(!Host::selects_this(addr), "{addr}");
        }
    }
}
