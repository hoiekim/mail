//! The consent page a user sees when a connector asks to read their mail.
//!
//! Plain HTML with no script, so it works under the app's Content Security
//! Policy. Every value written into it is escaped.

/// What the page shows and what its form posts back.
pub struct ConsentPage<'a> {
    /// The authorization request's parameters, carried as hidden fields.
    pub params: &'a [(&'a str, String)],
    pub client_name: &'a str,
    /// The host the browser goes back to.
    pub redirect_host: &'a str,
    /// The account signed in on this browser, when the request carried it.
    pub signed_in_as: Option<&'a str>,
    /// Ask for a username and password (password sign-in is on).
    pub password_form: bool,
    /// Where single sign-on starts and comes back here, when it is on.
    pub sso_url: Option<String>,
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

const STYLE: &str = "body{font-family:system-ui,sans-serif;background:#f4f4f5;color:#18181b;margin:0;display:flex;\
min-height:100vh;align-items:center;justify-content:center}main{background:#fff;border-radius:12px;padding:32px;\
max-width:420px;width:100%;box-shadow:0 1px 3px rgba(0,0,0,.1)}h1{font-size:20px;margin:0 0 16px}\
p{line-height:1.5}.error{color:#b91c1c}label{display:block;margin:12px 0 4px;font-size:14px}\
input[type=text],input[type=password]{width:100%;box-sizing:border-box;padding:8px;border:1px solid #d4d4d8;\
border-radius:6px;font-size:16px}.actions{display:flex;gap:8px;margin-top:20px}button{flex:1;padding:10px;\
border-radius:6px;border:1px solid #d4d4d8;font-size:16px;cursor:pointer;background:#fff}\
button[value=allow]{background:#18181b;color:#fff;border-color:#18181b}.muted{color:#71717a;font-size:14px}";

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
    body.push_str(&format!(
        "<p class=\"muted\">You will be sent back to <strong>{}</strong>.</p>",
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
            body.push_str(
                "<p class=\"muted\">Sign in to the account to connect. If you are already signed in to Mail \
                 in this browser, you can leave these empty.</p>\
                 <label for=\"username\">Username</label>\
                 <input type=\"text\" id=\"username\" name=\"username\" autocomplete=\"username\" autocapitalize=\"none\">\
                 <label for=\"password\">Password</label>\
                 <input type=\"password\" id=\"password\" name=\"password\" autocomplete=\"current-password\">",
            );
        }
        None => {}
    }
    body.push_str(
        "<div class=\"actions\"><button type=\"submit\" name=\"decision\" value=\"deny\">Cancel</button>\
         <button type=\"submit\" name=\"decision\" value=\"allow\">Allow</button></div></form>",
    );
    if page.signed_in_as.is_none() {
        if let Some(sso_url) = &page.sso_url {
            body.push_str(&format!(
                "<p class=\"muted\">Not signed in? <a href=\"{}\">Sign in with single sign-on</a>, then allow.</p>",
                escape(sso_url)
            ));
        }
    }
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
            sso_url: None,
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
    fn the_password_form_shows_only_when_not_signed_in() {
        let page = |signed_in_as, password_form| {
            render_consent(&ConsentPage {
                params: &[],
                client_name: "Claude",
                redirect_host: "claude.ai",
                signed_in_as,
                password_form,
                sso_url: Some("/api/auth/login?returnTo=%2Foauth".into()),
                error: None,
            })
        };
        assert!(page(None, true).contains("type=\"password\""));
        assert!(!page(None, false).contains("type=\"password\""));
        assert!(page(None, false).contains("single sign-on"));
        assert!(!page(Some("alice"), false).contains("single sign-on"));
    }
}
