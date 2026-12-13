//! The consent page a user sees when a connector asks to read their mail.
//!
//! Plain HTML with no script, so it works under the app's Content Security
//! Policy. Every value written into it is escaped.

/// What the page shows and what its form posts back.
pub struct ConsentPage<'a> {
    /// The authorization request's parameters, carried as hidden fields.
    pub params: &'a [(&'a str, String)],
    pub client_name: &'a str,
    /// Where the browser goes back to with the code (`config::redirect_destination`).
    pub redirect_host: &'a str,
    /// The account signed in on this browser, when the request carried it.
    pub signed_in_as: Option<&'a str>,
    /// Ask for a username and password (password sign-in is on).
    pub password_form: bool,
    /// Allow goes through a sign-in at the provider, unless the password
    /// form is filled in: single sign-on is on, and the browser is not
    /// signed in with a password.
    pub sso: bool,
    /// Why the last attempt failed.
    pub error: Option<&'a str>,
}

pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// The app's palette (`src/client/variables.css`): dark by default, light
/// when the system prefers it. The page cannot see a theme picked in the
/// app's Settings, which lives in the app itself.
const STYLE: &str = ":root{color-scheme:dark;--bg:#191919;--panel:#222;--divider:#474747;--textDim:#a3a3a3;\
--text:#d1d1d1;--textStrong:#e8e8e8;--orange:#f86828;--blue:#4a90d9}\
@media (prefers-color-scheme:light){:root{color-scheme:light;--bg:#f3f3f4;--panel:#fff;--divider:#d3d3d7;\
--textDim:#5c6066;--text:#24262a;--textStrong:#111214;--orange:#b8430e;--blue:#1b63c4}}\
body{font-family:system-ui,sans-serif;background:var(--bg);color:var(--text);margin:0;display:flex;\
min-height:100vh;align-items:center;justify-content:center;padding:16px;box-sizing:border-box}\
main{background:var(--panel);border-radius:12px;padding:24px;max-width:420px;width:100%;box-sizing:border-box;border:1px solid var(--divider)}h1{font-size:20px;margin:0 0 16px;\
color:var(--textStrong)}p{line-height:1.5}a{color:var(--blue)}.error{color:var(--orange)}label{display:block;\
margin:12px 0 4px;font-size:14px}input[type=text],input[type=password]{width:100%;box-sizing:border-box;\
padding:8px;border:1px solid var(--divider);border-radius:6px;font-size:16px;background:var(--bg);color:var(--text)}\
.actions{display:flex;flex-direction:row-reverse;gap:8px;margin-top:20px}button{flex:1;padding:10px;\
border-radius:6px;border:1px solid var(--divider);font-size:16px;cursor:pointer;background:var(--panel);\
color:var(--text)}button[value=allow]{background:var(--blue);color:#fff;border-color:var(--blue)}\
.muted{color:var(--textDim);font-size:14px}";

fn document(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width,initial-scale=1\"><meta name=\"referrer\" content=\"no-referrer\">\
         <title>{}</title><style>{STYLE}</style></head><body><main>{body}</main></body></html>",
        escape(title)
    )
}

pub fn render_consent(page: &ConsentPage) -> String {
    let mut body = String::new();
    body.push_str(&format!("<h1>Allow {} to read your mail?</h1>", escape(page.client_name)));
    body.push_str(
        "<p>It will be able to list, search and read the mail of your accounts, including domains shared \
         with you. It cannot send, change or delete anything.</p>",
    );
    // Any app can register and call itself anything; where the access goes
    // is what the user can check.
    body.push_str(&format!(
        "<p>Access goes to <strong>{}</strong>. Allow only if you started connecting from there: an app \
         can give itself any name.</p>",
        escape(page.redirect_host)
    ));
    if let Some(error) = page.error {
        body.push_str(&format!("<p class=\"error\" role=\"alert\">{}</p>", escape(error)));
    }
    body.push_str("<form method=\"post\" action=\"/oauth/authorize\">");
    for (name, value) in page.params {
        body.push_str(&format!(
            "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
            escape(name),
            escape(value)
        ));
    }
    match page.signed_in_as {
        Some(username) => {
            body.push_str(&format!("<p>Signed in as <strong>{}</strong>.</p>", escape(username)));
        }
        None if page.password_form => {
            body.push_str(if page.sso {
                "<p class=\"muted\">Sign in to the account to connect, or leave these empty to sign in with \
                 single sign-on.</p>"
            } else {
                "<p class=\"muted\">Sign in to the account to connect. If you are already signed in to Mail \
                 in this browser, you can leave these empty.</p>"
            });
            body.push_str(
                "<label for=\"username\">Username</label>\
                 <input type=\"text\" id=\"username\" name=\"username\" autocomplete=\"username\" autocapitalize=\"none\">\
                 <label for=\"password\">Password</label>\
                 <input type=\"password\" id=\"password\" name=\"password\" autocomplete=\"current-password\">",
            );
        }
        None => {}
    }
    if page.sso && (page.signed_in_as.is_some() || !page.password_form) {
        body.push_str(
            "<p class=\"muted\">Allow asks you to sign in with single sign-on, to confirm the account \
             this connection is for.</p>",
        );
    }
    body.push_str(
        // Allow comes first, so pressing Enter in a field allows (the first
        // submit button is the form's default); the row is laid out reversed
        // to show Cancel on the left.
        "<div class=\"actions\"><button type=\"submit\" name=\"decision\" value=\"allow\">Allow</button>\
         <button type=\"submit\" name=\"decision\" value=\"deny\">Cancel</button></div></form>",
    );
    document("Connect to Mail", &body)
}

/// A page for a request that cannot be sent back to its client.
pub fn render_error(message: &str) -> String {
    document(
        "Cannot connect",
        &format!("<h1>This connection request is not valid</h1><p class=\"error\">{}</p>", escape(message)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_escaped() {
        let params = [("state", "\"><script>alert(1)</script>".to_string())];
        let html = render_consent(&ConsentPage {
            params: &params,
            client_name: "<b>Claude</b>",
            redirect_host: "claude.ai",
            signed_in_as: Some("a&b"),
            password_form: true,
            sso: false,
            error: Some("<i>bad</i>"),
        });
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<b>Claude"));
        assert!(!html.contains("<i>bad"));
        assert!(html.contains("&quot;&gt;&lt;script&gt;"));
        assert!(html.contains("a&amp;b"));
        // Signed in: no password fields.
        assert!(!html.contains("type=\"password\""));
    }

    #[test]
    fn allow_is_the_default_button() {
        let html = render_consent(&ConsentPage {
            params: &[],
            client_name: "Claude",
            redirect_host: "claude.ai",
            signed_in_as: None,
            password_form: true,
            sso: false,
            error: None,
        });
        let first_submit = html.find("type=\"submit\"").unwrap();
        assert!(html[first_submit..].starts_with("type=\"submit\" name=\"decision\" value=\"allow\""));
    }

    #[test]
    fn the_password_form_shows_only_when_not_signed_in() {
        let page = |signed_in_as, password_form, sso| {
            render_consent(&ConsentPage {
                params: &[],
                client_name: "Claude",
                redirect_host: "claude.ai",
                signed_in_as,
                password_form,
                sso,
                error: None,
            })
        };
        assert!(page(None, true, false).contains("type=\"password\""));
        assert!(!page(None, false, true).contains("type=\"password\""));
        assert!(!page(Some("alice"), true, false).contains("type=\"password\""));
    }

    #[test]
    fn the_page_says_when_allow_goes_through_single_sign_on() {
        let page = |signed_in_as, password_form, sso| {
            render_consent(&ConsentPage {
                params: &[],
                client_name: "Claude",
                redirect_host: "claude.ai",
                signed_in_as,
                password_form,
                sso,
                error: None,
            })
        };
        let through_sso = "Allow asks you to sign in with single sign-on";
        assert!(page(None, false, true).contains(through_sso));
        assert!(page(Some("alice"), true, true).contains(through_sso));
        // With the password form, its own words say so.
        assert!(!page(None, true, true).contains(through_sso));
        assert!(page(None, true, true).contains("leave these empty to sign in with single sign-on"));
        assert!(!page(None, true, false).contains("single sign-on"));
        assert!(!page(Some("alice"), true, false).contains("single sign-on"));
    }
}
