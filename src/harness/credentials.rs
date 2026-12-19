//! The credential variables a claude child is given, and what is recorded of
//! them.
//!
//! Two variables are tracked: `CLAUDE_CODE_OAUTH_TOKEN` and
//! `ANTHROPIC_API_KEY`. For each, `ChildCredentials` works out the value the
//! child sees and where it came from: the token `claude_token_command`
//! printed for this invocation, the profile's `env` (which shadows the
//! inherited value, an empty one included), or `hrafnar`'s own environment.
//! That one computation feeds three readers, so they cannot disagree: the
//! token fallback's "the child already has a credential" check, the
//! `Redactor` that removes the values from what is printed and recorded,
//! and `auth_inputs`, the record of which variables were supplied.
//!
//! The record says which variables hrafnar supplied and from where, never a
//! value: a record may say which auth method was used, never the account or
//! token. It is not a claim about which credential claude selected, nor
//! which one a provider refused; claude reports neither (its `init` event's
//! `apiKeySource` reads `none` for a login and an inherited token alike).

use super::claude_token::TOKEN_VAR;

/// The environment variable claude reads an Anthropic API key from.
pub const API_KEY_VAR: &str = "ANTHROPIC_API_KEY";

/// Every tracked credential variable.
pub const TRACKED: [&str; 2] = [TOKEN_VAR, API_KEY_VAR];

/// Where a supplied variable's value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Inherited from `hrafnar`'s own environment.
    Ambient,
    /// Set by the profile's `env`.
    Profile,
    /// The token `claude_token_command` printed, injected for this
    /// invocation.
    TokenCommand,
    /// An origin a newer build wrote.
    #[serde(other)]
    Unknown,
}

/// One tracked variable present in the child's environment. Names only.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuthInput {
    pub var: String,
    pub origin: Origin,
    /// Present but blank: an explicit empty or whitespace-only value, which
    /// claude cannot authenticate with but which still shadows any other.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub empty: bool,
}

/// `auth_inputs` on an invocation's records, in three states kept apart on
/// disk: absent (`Untracked`: not a claude invocation, a row from before the
/// field, a panicked attempt whose spawn nobody knows of, or a value that
/// could not be read), `null` (`NotSpawned`: no spawn was requested, so no
/// environment was supplied), and an array (`Supplied`), `[]` when none of
/// the tracked variables was present.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AuthInputs {
    #[default]
    Untracked,
    NotSpawned,
    Supplied(Vec<AuthInput>),
}

impl AuthInputs {
    pub fn is_untracked(&self) -> bool {
        matches!(self, Self::Untracked)
    }
}

impl serde::Serialize for AuthInputs {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Supplied(inputs) => inputs.serialize(s),
            Self::Untracked | Self::NotSpawned => s.serialize_none(),
        }
    }
}

/// Called only for a present field (the records use `serde(default)` for an
/// absent one). A value that does not read as inputs is taken as not
/// recorded rather than failing its record.
impl<'de> serde::Deserialize<'de> for AuthInputs {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match <Option<serde_json::Value>>::deserialize(d)? {
            None => Self::NotSpawned,
            Some(value) => serde_json::from_value(value)
                .map(Self::Supplied)
                .unwrap_or(Self::Untracked),
        })
    }
}

/// The one test of whether a credential value can be used: anything but
/// blank.
pub fn usable(value: &str) -> bool {
    !value.trim().is_empty()
}

/// A tracked variable as the child sees it.
#[derive(Clone)]
pub(super) struct Credential {
    pub var: &'static str,
    pub origin: Origin,
    pub value: String,
}

/// The tracked variables a claude child is launched with.
#[derive(Clone, Default)]
pub(super) struct ChildCredentials(Vec<Credential>);

impl ChildCredentials {
    /// For a child launched with `profile` over this process's environment,
    /// and `injected` as its OAuth token when the token command supplied one.
    pub fn of(
        profile: Option<&std::collections::BTreeMap<String, String>>,
        injected: Option<&str>,
    ) -> Self {
        Self::with_ambient(profile, injected, |name| {
            std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
        })
    }

    fn with_ambient(
        profile: Option<&std::collections::BTreeMap<String, String>>,
        injected: Option<&str>,
        ambient: impl Fn(&str) -> Option<String>,
    ) -> Self {
        Self(
            TRACKED
                .iter()
                .filter_map(|&var| {
                    let (origin, value) = match (
                        injected.filter(|_| var == TOKEN_VAR),
                        profile.and_then(|p| p.get(var)),
                    ) {
                        (Some(token), _) => (Origin::TokenCommand, token.to_owned()),
                        (None, Some(value)) => (Origin::Profile, value.clone()),
                        (None, None) => (Origin::Ambient, ambient(var)?),
                    };
                    Some(Credential { var, origin, value })
                })
                .collect(),
        )
    }

    pub fn iter(&self) -> impl Iterator<Item = &Credential> {
        self.0.iter()
    }

    /// Whether `var` holds a usable value.
    pub fn has_usable(&self, var: &str) -> bool {
        self.0.iter().any(|c| c.var == var && usable(&c.value))
    }

    /// The variables holding a usable value, in `TRACKED` order.
    pub fn usable_vars(&self) -> Vec<&'static str> {
        self.0
            .iter()
            .filter(|c| usable(&c.value))
            .map(|c| c.var)
            .collect()
    }

    /// What is recorded: names, origins and the empty flag, never a value.
    pub fn inputs(&self) -> Vec<AuthInput> {
        self.0
            .iter()
            .map(|c| AuthInput {
                var: c.var.to_owned(),
                origin: c.origin,
                empty: !usable(&c.value),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn each_variable_takes_the_injected_then_the_profile_then_the_ambient_value() {
        let ambient = |name: &str| match name {
            TOKEN_VAR => Some("ambient-token".to_owned()),
            API_KEY_VAR => Some(String::new()),
            _ => None,
        };
        // Nothing set by hrafnar: both inherited, the blank key flagged.
        let inherited = ChildCredentials::with_ambient(None, None, ambient);
        assert_eq!(
            inherited.inputs(),
            [
                AuthInput {
                    var: TOKEN_VAR.into(),
                    origin: Origin::Ambient,
                    empty: false
                },
                AuthInput {
                    var: API_KEY_VAR.into(),
                    origin: Origin::Ambient,
                    empty: true
                },
            ]
        );
        assert_eq!(inherited.usable_vars(), [TOKEN_VAR]);
        // A profile's blank token shadows the inherited one; the injected
        // token replaces the variable it sets and no other.
        let profile = env(&[(TOKEN_VAR, " "), (API_KEY_VAR, "profile-key")]);
        let shadowed = ChildCredentials::with_ambient(Some(&profile), None, ambient);
        assert_eq!(shadowed.usable_vars(), [API_KEY_VAR]);
        assert!(shadowed.inputs()[0].empty);
        assert_eq!(shadowed.inputs()[0].origin, Origin::Profile);
        let injected = ChildCredentials::with_ambient(Some(&profile), Some("cmd-token"), ambient);
        let origins: Vec<_> = injected.inputs().iter().map(|i| i.origin).collect();
        assert_eq!(origins, [Origin::TokenCommand, Origin::Profile]);
        // Nothing present anywhere: an empty list, not an absent one.
        let none = ChildCredentials::with_ambient(None, None, |_| None);
        assert!(none.inputs().is_empty());
    }

    #[test]
    fn absent_null_and_an_empty_list_stay_apart_and_no_value_is_written() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Row {
            #[serde(default, skip_serializing_if = "AuthInputs::is_untracked")]
            auth_inputs: AuthInputs,
        }
        let read = |json: &str| serde_json::from_str::<Row>(json).expect("row").auth_inputs;
        assert_eq!(read("{}"), AuthInputs::Untracked);
        assert_eq!(read(r#"{"auth_inputs":null}"#), AuthInputs::NotSpawned);
        assert_eq!(
            read(r#"{"auth_inputs":[]}"#),
            AuthInputs::Supplied(Vec::new())
        );
        // A damaged value reads as not recorded and fails nothing; an origin
        // a newer build wrote reads as unknown.
        assert_eq!(read(r#"{"auth_inputs":7}"#), AuthInputs::Untracked);
        assert_eq!(
            read(r#"{"auth_inputs":[{"var":"X","origin":"vault"}]}"#),
            AuthInputs::Supplied(vec![AuthInput {
                var: "X".into(),
                origin: Origin::Unknown,
                empty: false
            }])
        );
        let write = |auth_inputs| serde_json::to_string(&Row { auth_inputs }).expect("write");
        assert_eq!(write(AuthInputs::Untracked), "{}");
        assert_eq!(write(AuthInputs::NotSpawned), r#"{"auth_inputs":null}"#);
        let secret = "sk-ant-api03-0123456789abcdefghijklmnop";
        let supplied =
            ChildCredentials::with_ambient(Some(&env(&[(API_KEY_VAR, secret)])), None, |_| None);
        let written = write(AuthInputs::Supplied(supplied.inputs()));
        assert_eq!(
            written,
            r#"{"auth_inputs":[{"var":"ANTHROPIC_API_KEY","origin":"profile"}]}"#
        );
        assert!(!written.contains(secret));
    }
}
