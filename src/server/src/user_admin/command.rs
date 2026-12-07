//! `mail-server user <command>`: reads the same environment as the server
//! (the database settings and `EMAIL_DOMAIN`), and brings the schema to what
//! the server expects before it writes, as the server's boot does.
//!
//! ```text
//! mail-server user create alice --domain example.com   # alice also receives *@example.com
//! printf '%s\n' "$PASSWORD" | mail-server user create bob
//! ```

use anyhow::anyhow;
use tokio::runtime::Runtime;

use super::password_input::{read_new_password, NewPassword};
use super::{add_domain, create_user, disable_user, set_password, NewAccount, PostgresUserAdminStore};
use crate::postgres::initialize::{initialize_domains, initialize_postgres};
use crate::postgres::pool;

/// The commands, one usage line each.
pub const COMMANDS: &str = "  mail-server user create <username> [--email <address>] [--domain <name>]...
  mail-server user set-password <username>
  mail-server user add-domain <username> <domain>
  mail-server user disable <username>";

fn usage() -> String {
    format!("Usage:\n{COMMANDS}")
}

#[derive(Debug, PartialEq)]
enum Command {
    Create { username: String, email: Option<String>, domains: Vec<String> },
    SetPassword { username: String },
    AddDomain { username: String, domain: String },
    Disable { username: String },
}

/// The command `args` name, or what to answer instead. Options may come
/// anywhere after the command name, and arguments past the ones a command
/// takes are ignored.
fn parse(args: &[String]) -> Result<Command, String> {
    let (command, rest) = match args.split_first() {
        Some((command, rest)) => (command.as_str(), rest),
        None => ("", args),
    };
    let mut positional = Vec::new();
    let mut domains = Vec::new();
    let mut email = None;
    let mut rest = rest.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--domain" => domains.push(rest.next().ok_or_else(usage)?.clone()),
            "--email" => email = Some(rest.next().ok_or_else(usage)?.clone()),
            option if option.starts_with("--") => return Err(format!("Unknown option {option}\n{}", usage())),
            _ => positional.push(arg.clone()),
        }
    }
    let given = |index: usize| positional.get(index).filter(|value| !value.is_empty()).cloned();
    let username = given(0).ok_or_else(usage)?;
    match command {
        "create" => Ok(Command::Create { username, email, domains }),
        "set-password" => Ok(Command::SetPassword { username }),
        "add-domain" => Ok(Command::AddDomain { username, domain: given(1).ok_or_else(usage)? }),
        "disable" => Ok(Command::Disable { username }),
        _ => Err(usage()),
    }
}

enum Failure {
    /// Answered on standard error, exit 1.
    Refused(anyhow::Error),
    /// Ctrl-C at a password prompt, exit 130.
    Interrupted,
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Failure {
        Failure::Refused(error)
    }
}

/// Runs `mail-server user <args>` and returns the exit code: 0 when the
/// command did what it says on standard output, 1 when it was refused, with
/// the reason on standard error, and 130 on Ctrl-C at a password prompt.
pub fn run(args: &[String]) -> i32 {
    let command = match parse(args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("the runtime starts");
    let code = match execute(&runtime, command) {
        Ok(done) => {
            println!("{done}");
            0
        }
        Err(Failure::Refused(error)) => {
            eprintln!("{error:#}");
            1
        }
        Err(Failure::Interrupted) => 130,
    };
    pool().end();
    code
}

fn execute(runtime: &Runtime, command: Command) -> Result<String, Failure> {
    runtime.block_on(async {
        initialize_postgres().await?;
        initialize_domains().await
    })?;

    let store = PostgresUserAdminStore;
    match command {
        Command::Create { username, email, domains } => {
            let password = read_password()?;
            let input =
                NewAccount { username: &username, password: &password, email: email.as_deref(), domains: &domains };
            let created = runtime.block_on(create_user(&store, input))?;
            Ok(format!(
                "Created {} ({}), receiving mail for {}.",
                created.username,
                created.email,
                created.domains.join(", ")
            ))
        }
        Command::SetPassword { username } => {
            let password = read_password()?;
            runtime.block_on(set_password(&store, &username, &password))?;
            Ok(format!("Set a new password for {username}."))
        }
        Command::AddDomain { username, domain } => {
            let name = runtime.block_on(add_domain(&store, &username, &domain))?;
            Ok(format!("{username} now owns {name}."))
        }
        Command::Disable { username } => {
            runtime.block_on(disable_user(&store, &username))?;
            Ok(format!("{username} can no longer sign in with a password; its sessions ended."))
        }
    }
}

fn read_password() -> Result<String, Failure> {
    match read_new_password().map_err(anyhow::Error::from)? {
        NewPassword::Entered(password) => Ok(password),
        NewPassword::Mismatch => Err(anyhow!("The passwords don't match.").into()),
        NewPassword::Interrupted => Err(Failure::Interrupted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Command, String> {
        parse(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn create_takes_an_email_and_any_number_of_domains_anywhere_after_the_command() {
        assert_eq!(
            parsed(&[
                "create", "--domain", "example.com", "alice", "--email", "a@example.org", "--domain", "example.org",
            ]),
            Ok(Command::Create {
                username: "alice".into(),
                email: Some("a@example.org".into()),
                domains: vec!["example.com".into(), "example.org".into()],
            })
        );
        assert_eq!(
            parsed(&["create", "alice", "--email", "a@example.org", "--email", "b@example.org"]),
            Ok(Command::Create { username: "alice".into(), email: Some("b@example.org".into()), domains: vec![] })
        );
    }

    #[test]
    fn an_option_takes_the_next_argument_as_its_value_whatever_it_is() {
        assert_eq!(
            parsed(&["create", "alice", "--domain", "--email"]),
            Ok(Command::Create { username: "alice".into(), email: None, domains: vec!["--email".into()] })
        );
    }

    #[test]
    fn each_command_takes_its_arguments_and_ignores_the_rest() {
        assert_eq!(parsed(&["set-password", "alice", "extra"]), Ok(Command::SetPassword { username: "alice".into() }));
        assert_eq!(
            parsed(&["disable", "alice", "--domain", "x.example"]),
            Ok(Command::Disable { username: "alice".into() })
        );
        assert_eq!(
            parsed(&["add-domain", "alice", "example.org", "extra"]),
            Ok(Command::AddDomain { username: "alice".into(), domain: "example.org".into() })
        );
        // A single dash is no option.
        assert_eq!(parsed(&["disable", "-x"]), Ok(Command::Disable { username: "-x".into() }));
    }

    #[test]
    fn a_missing_or_empty_argument_an_unknown_command_or_a_dangling_option_answers_the_usage() {
        for args in [
            &[][..],
            &["create"],
            &["create", ""],
            &["add-domain", "alice"],
            &["add-domain", "alice", ""],
            &["frobnicate", "alice"],
            &["--domain", "x.example", "create", "alice"],
            &["create", "alice", "--domain"],
            &["create", "alice", "--email"],
        ] {
            assert_eq!(parsed(args), Err(usage()), "{args:?}");
        }
    }

    #[test]
    fn an_unknown_option_is_named_before_the_usage() {
        assert_eq!(parsed(&["create", "alice", "--bogus"]), Err(format!("Unknown option --bogus\n{}", usage())));
        assert_eq!(
            parsed(&["create", "--domain=x.example", "alice"]),
            Err(format!("Unknown option --domain=x.example\n{}", usage()))
        );
    }
}
