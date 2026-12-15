//! What a connection may do: read the user's mail, or read it and send mail
//! as them. [`READ`] opens the tools that read; [`SEND`] also opens
//! `send_mail`, and implies [`READ`], since an agent writes a mail from what
//! it read. The user picks on the consent page when the client asked to
//! send, and every code and token of the grant carries what they picked.

/// Reading mail: every tool that only reads.
pub const READ: &str = "mail.read";
/// Sending mail too, from the addresses the user may send from.
pub const SEND: &str = "mail.send";

/// The scopes the discovery documents and the bearer challenge name.
pub const SUPPORTED: [&str; 2] = [READ, SEND];

/// What a connection may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    ReadSend,
}

impl Access {
    /// The space-separated scope a code or token of this access carries, and
    /// the token endpoint answers.
    pub fn scope(self) -> String {
        match self {
            Access::Read => READ.to_string(),
            Access::ReadSend => format!("{READ} {SEND}"),
        }
    }

    pub fn can_send(self) -> bool {
        self == Access::ReadSend
    }
}

/// The space-separated form of [`SUPPORTED`].
pub fn supported_text() -> String {
    SUPPORTED.join(" ")
}

/// The most an authorization request's `scope` asks for: [`Access::ReadSend`]
/// when it names [`SEND`], otherwise [`Access::Read`], also when it names
/// none. `None` when it names a scope this server does not know.
pub fn requested(scope: Option<&str>) -> Option<Access> {
    let names: Vec<&str> = scope.unwrap_or("").split(' ').filter(|name| !name.is_empty()).collect();
    if names.iter().any(|name| !SUPPORTED.contains(name)) {
        return None;
    }
    Some(if names.contains(&SEND) { Access::ReadSend } else { Access::Read })
}

/// What a code or token carrying `scope` may do. Only this server writes
/// that scope, and every one written before sending existed is `mail.read`:
/// anything but a scope naming [`SEND`] reads only.
pub fn granted(scope: &str) -> Access {
    if scope.split(' ').any(|name| name == SEND) {
        Access::ReadSend
    } else {
        Access::Read
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_asks_for_sending_only_by_naming_it() {
        assert_eq!(requested(None), Some(Access::Read));
        assert_eq!(requested(Some("")), Some(Access::Read));
        assert_eq!(requested(Some("mail.read")), Some(Access::Read));
        for scope in ["mail.send", "mail.read mail.send", "mail.send mail.read", " mail.read  mail.send "] {
            assert_eq!(requested(Some(scope)), Some(Access::ReadSend), "{scope}");
        }
        for scope in ["mail.write", "mail.read mail.delete", "MAIL.SEND", "mail.read,mail.send"] {
            assert_eq!(requested(Some(scope)), None, "{scope}");
        }
    }

    #[test]
    fn a_grant_sends_only_when_its_scope_names_sending() {
        assert_eq!(granted("mail.read"), Access::Read);
        assert_eq!(granted(""), Access::Read);
        assert_eq!(granted("mail.read mail.send"), Access::ReadSend);
        assert_eq!(granted("mail.sender"), Access::Read);
        assert_eq!(granted(&Access::ReadSend.scope()), Access::ReadSend);
        assert_eq!(granted(&Access::Read.scope()), Access::Read);
    }

    #[test]
    fn the_supported_scopes() {
        assert_eq!(supported_text(), "mail.read mail.send");
        assert_eq!(Access::Read.scope(), "mail.read");
        assert_eq!(Access::ReadSend.scope(), "mail.read mail.send");
        assert!(!Access::Read.can_send());
        assert!(Access::ReadSend.can_send());
    }
}
