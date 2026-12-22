//! What is left on the account of a model provider pi is logged into.
//!
//! pi fronts many providers and records only the tokens a session spent, so the
//! remaining quota or balance has to come from the provider itself. Each one
//! listed in [`PROVIDERS`] has an endpoint that answers for the same credential
//! pi uses, read here from pi's `auth.json` (or the environment variable pi
//! would fall back to).
//!
//! Everything is read-only: an expired OAuth login is reported, never renewed,
//! because a refresh token is single-use and pi owns it. A credential is only
//! ever sent to its own provider's host.

use std::collections::HashMap;
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use super::builtin::strip_jsonc_comments;
use super::usage::{
    iso8601_to_unix_secs, parse_claude_rate_limits, pi_agent_dir, window_label, RateLimitWindow,
};
use crate::util::now_millis;

/// Money left on an account, for a provider that bills by balance.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountBalance {
    /// Human label, e.g. "purchased credits".
    pub label: String,
    pub remaining: f64,
    /// The full amount `remaining` counts down from, when there is one.
    pub limit: Option<f64>,
    /// ISO 4217 code.
    pub currency: String,
}

/// One provider account's remaining usage.
#[derive(Debug, Clone)]
pub struct AccountUsage {
    /// The provider's display name.
    pub provider: &'static str,
    pub windows: Vec<RateLimitWindow>,
    pub balances: Vec<AccountBalance>,
}

type Limits = (Vec<RateLimitWindow>, Vec<AccountBalance>);

/// An endpoint and how to read its answer.
type Source = (&'static str, fn(&Value) -> Limits);

/// Which of pi's two kinds of login a usage endpoint answers for.
#[derive(Clone, Copy, PartialEq)]
enum Login {
    ApiKey,
    Subscription,
    Either,
}

struct Provider {
    /// pi's id for it: the key in `auth.json` and the prefix of a model name.
    id: &'static str,
    name: &'static str,
    login: Login,
    /// The environment variable pi reads its API key from.
    env: Option<&'static str>,
    /// Endpoints to try in order until one has something to report.
    sources: &'static [Source],
}

const PROVIDERS: &[Provider] = &[
    // https://docs.ollama.com/api/balance
    Provider {
        id: "ollama-cloud",
        name: "Ollama Cloud",
        login: Login::ApiKey,
        env: Some("OLLAMA_API_KEY"),
        sources: &[("https://ollama.com/api/balance", parse_ollama)],
    },
    // What Claude Code's own `/usage` reads. An API key has no such windows.
    Provider {
        id: "anthropic",
        name: "Anthropic",
        login: Login::Subscription,
        env: None,
        sources: &[("https://api.anthropic.com/api/oauth/usage", parse_anthropic)],
    },
    // What the Codex CLI's `/status` reads.
    Provider {
        id: "openai-codex",
        name: "OpenAI Codex",
        login: Login::Subscription,
        env: None,
        sources: &[("https://chatgpt.com/backend-api/wham/usage", parse_codex)],
    },
    // https://openrouter.ai/docs/api-reference/limits: `/key` has the key's own
    // cap; a key without one spends the account's credits.
    Provider {
        id: "openrouter",
        name: "OpenRouter",
        login: Login::Either,
        env: Some("OPENROUTER_API_KEY"),
        sources: &[
            ("https://openrouter.ai/api/v1/key", parse_openrouter_key),
            (
                "https://openrouter.ai/api/v1/credits",
                parse_openrouter_credits,
            ),
        ],
    },
    // https://api-docs.deepseek.com/api/get-user-balance
    Provider {
        id: "deepseek",
        name: "DeepSeek",
        login: Login::ApiKey,
        env: Some("DEEPSEEK_API_KEY"),
        sources: &[("https://api.deepseek.com/user/balance", parse_deepseek)],
    },
    // https://platform.kimi.ai/docs/api/balance
    Provider {
        id: "moonshotai",
        name: "Moonshot AI",
        login: Login::ApiKey,
        env: Some("MOONSHOT_API_KEY"),
        sources: &[(
            "https://api.moonshot.ai/v1/users/me/balance",
            parse_moonshot,
        )],
    },
    // https://vercel.com/docs/ai-gateway/sdks-and-apis/rest-api
    Provider {
        id: "vercel-ai-gateway",
        name: "Vercel AI Gateway",
        login: Login::ApiKey,
        env: Some("AI_GATEWAY_API_KEY"),
        sources: &[("https://ai-gateway.vercel.sh/v1/credits", parse_vercel)],
    },
];

/// Ollama allows ten balance reads a minute per account and asks for one. The
/// UI polls every five seconds, from any number of tabs.
const CACHE_TTL: Duration = Duration::from_secs(60);

type Reading = Result<AccountUsage, String>;

static CACHE: Mutex<Option<HashMap<&'static str, (Instant, Reading)>>> = Mutex::new(None);

/// What is left on the account pi uses for `provider_id`, or, as a sentence for
/// the UI, why that can't be told. **Blocking**: calls the provider at most once
/// a minute, failures included.
pub fn account_usage(provider_id: &str) -> Reading {
    let Some(provider) = PROVIDERS.iter().find(|p| p.id == provider_id) else {
        return Err(format!(
            "Remaining usage isn't shown for `{provider_id}`: ASM knows no usage endpoint for it."
        ));
    };
    if let Some((at, reading)) = CACHE
        .lock()
        .ok()
        .and_then(|cache| cache.as_ref()?.get(provider.id).cloned())
    {
        if at.elapsed() < CACHE_TTL {
            return reading;
        }
    }
    let reading = read_account(provider);
    if let Ok(mut cache) = CACHE.lock() {
        cache
            .get_or_insert_with(HashMap::new)
            .insert(provider.id, (Instant::now(), reading.clone()));
    }
    reading
}

fn read_account(provider: &Provider) -> Reading {
    let dir = pi_agent_dir().ok_or("No home directory to find pi's login in.")?;
    let models_json = fs::read_to_string(dir.join("models.json")).unwrap_or_default();
    if has_custom_endpoint(&models_json, provider.id) {
        return Err(format!(
            "Remaining usage isn't shown: pi's models.json sends {} to a custom endpoint.",
            provider.name
        ));
    }
    let auth = fs::read_to_string(dir.join("auth.json")).unwrap_or_default();
    let auth = serde_json::from_str(auth.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    let env = |name: &str| std::env::var(name).ok();
    let credential = credential(provider, &auth, env, now_millis())?;

    let mut limits = Limits::default();
    for (url, parse) in provider.sources {
        limits = parse(&get(provider, url, &credential)?);
        if !(limits.0.is_empty() && limits.1.is_empty()) {
            break;
        }
    }
    let (windows, balances) = limits;
    if windows.is_empty() && balances.is_empty() {
        return Err(format!("{} reported no limit or balance.", provider.name));
    }
    Ok(AccountUsage {
        provider: provider.name,
        windows,
        balances,
    })
}

fn get(provider: &Provider, url: &str, credential: &Credential) -> Result<Value, String> {
    let mut request = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(4))
        .build()
        .get(url)
        .set("Authorization", &format!("Bearer {}", credential.token));
    if provider.id == "anthropic" {
        request = request.set("anthropic-beta", "oauth-2025-04-20");
    }
    if let Some(account) = &credential.account_id {
        request = request.set("ChatGPT-Account-Id", account);
    }
    let name = provider.name;
    match request.call() {
        Ok(response) => response
            .into_json()
            .map_err(|_| format!("{name}'s usage endpoint sent an answer ASM can't read.")),
        Err(ureq::Error::Status(401 | 403, _)) => Err(format!(
            "{name}'s usage endpoint refused the login pi has stored."
        )),
        Err(ureq::Error::Status(code, _)) => {
            Err(format!("{name}'s usage endpoint answered HTTP {code}."))
        }
        Err(ureq::Error::Transport(_)) => {
            Err(format!("{name}'s usage endpoint couldn't be reached."))
        }
    }
}

// ---------- credentials ----------

/// Deliberately not `Debug`: it holds a secret.
struct Credential {
    token: String,
    /// Codex logins name the ChatGPT account they belong to.
    account_id: Option<String>,
}

/// Whether pi's `models.json` overrides where this provider's requests go. The
/// key then belongs to that endpoint, and the provider must not be shown it.
fn has_custom_endpoint(models_json: &str, provider_id: &str) -> bool {
    let text = strip_jsonc_comments(models_json.trim_start_matches('\u{feff}'));
    serde_json::from_str::<Value>(&text)
        .is_ok_and(|v| v["providers"][provider_id]["baseUrl"].is_string())
}

/// The credential pi would use for `provider`: the one stored in `auth.json`,
/// else its environment variable.
fn credential(
    provider: &Provider,
    auth: &Value,
    env: impl Fn(&str) -> Option<String>,
    now_ms: i64,
) -> Result<Credential, String> {
    let name = provider.name;
    let entry = &auth[provider.id];
    let key = |token: String| Credential {
        token,
        account_id: None,
    };
    match entry["type"].as_str() {
        Some("oauth") if provider.login != Login::ApiKey => {
            if entry["expires"].as_i64().is_some_and(|at| at <= now_ms) {
                return Err(format!(
                    "pi's {name} login has expired. pi renews it the next time it uses {name}."
                ));
            }
            let token = entry["access"].as_str().filter(|t| !t.is_empty());
            Ok(Credential {
                token: token
                    .ok_or_else(|| format!("pi's {name} login has no access token."))?
                    .to_string(),
                account_id: entry["accountId"].as_str().map(str::to_string),
            })
        }
        Some("api_key") if provider.login != Login::Subscription => {
            // The entry's own `env` values win over the process environment.
            let lookup = |var: &str| {
                let own = entry["env"][var].as_str().map(str::to_string);
                own.or_else(|| env(var))
            };
            resolve_key(entry["key"].as_str().unwrap_or_default(), lookup)
                .map(key)
                .ok_or_else(|| {
                    format!(
                        "Remaining usage isn't shown: pi's {name} key comes from a command or \
                         variable ASM doesn't resolve."
                    )
                })
        }
        Some(_) => Err(format!(
            "Remaining usage isn't shown: {name} doesn't report it for this kind of login."
        )),
        None => provider
            .env
            .and_then(env)
            .filter(|k| !k.is_empty())
            .map(key)
            .ok_or_else(|| {
                format!("Remaining usage isn't shown: ASM found no {name} login that reports it.")
            }),
    }
}

/// A key as `auth.json` writes it: the key itself, or `$NAME` / `${NAME}` for an
/// environment variable. `!command` is left to pi: running a password manager
/// from a background poll could prompt the user every minute.
fn resolve_key(raw: &str, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let key = if let Some(var) = raw.strip_prefix('$') {
        let var = var
            .strip_prefix('{')
            .and_then(|v| v.strip_suffix('}'))
            .unwrap_or(var);
        let is_name = var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        env(var).filter(|_| is_name)?
    } else if raw.starts_with('!') || raw.contains('$') {
        return None;
    } else {
        raw.to_string()
    };
    (!key.is_empty()).then_some(key)
}

// ---------- answers ----------

/// A number, or a number in a string: several of these APIs send money as text.
fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.trim().parse().ok())
        .filter(|n: &f64| n.is_finite())
}

fn time(v: &Value) -> Option<i64> {
    v.as_str().and_then(iso8601_to_unix_secs)
}

fn dollars(label: &str, remaining: f64, limit: Option<f64>) -> AccountBalance {
    AccountBalance {
        label: label.to_string(),
        remaining,
        limit,
        currency: "USD".to_string(),
    }
}

/// How much of `limit` is gone, in percent.
fn percent_used(remaining: f64, limit: f64) -> f64 {
    ((1.0 - remaining / limit) * 100.0).clamp(0.0, 100.0)
}

/// Older plans report the share left of each window; current ones a dollar
/// allowance per billing period. Credits bought on top are separate.
fn parse_ollama(v: &Value) -> Limits {
    let (mut windows, mut balances) = Limits::default();
    let included = &v["included"];
    for (key, minutes) in [("session", 300), ("weekly", 10_080), ("monthly", 43_200)] {
        let window = &included[key];
        if let Some(left) = number(&window["remaining_percent"]) {
            windows.push(RateLimitWindow {
                label: if key == "monthly" {
                    key.to_string()
                } else {
                    window_label(minutes)
                },
                used_percent: (100.0 - left).clamp(0.0, 100.0),
                window_minutes: Some(minutes),
                resets_at: time(&window["resets_at"]),
            });
        }
    }
    if let (Some(left), Some(allowance)) = (
        number(&included["balance_usd"]),
        number(&included["allowance_usd"]),
    ) {
        if allowance > 0.0 {
            windows.push(RateLimitWindow {
                label: "plan allowance".to_string(),
                used_percent: percent_used(left, allowance),
                window_minutes: None,
                resets_at: time(&included["period"]["until"]),
            });
        }
        balances.push(dollars("plan allowance", left, Some(allowance)));
    }
    if let Some(credits) = number(&v["purchased"]["balance_usd"]) {
        // Most accounts never buy any; a zero is only news when it is all there is.
        if credits > 0.0 || (windows.is_empty() && balances.is_empty()) {
            balances.push(dollars("purchased credits", credits, None));
        }
    }
    (windows, balances)
}

fn parse_anthropic(v: &Value) -> Limits {
    (parse_claude_rate_limits(v), Vec::new())
}

fn parse_codex(v: &Value) -> Limits {
    let windows = ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|key| {
            let window = &v["rate_limit"][*key];
            let minutes = window["limit_window_seconds"].as_u64()?.div_ceil(60);
            Some(RateLimitWindow {
                label: window_label(minutes),
                used_percent: number(&window["used_percent"])?,
                window_minutes: Some(minutes),
                resets_at: window["reset_at"].as_i64(),
            })
        })
        .collect();
    (windows, Vec::new())
}

fn parse_openrouter_key(v: &Value) -> Limits {
    let data = &v["data"];
    let (Some(left), Some(limit)) = (number(&data["limit_remaining"]), number(&data["limit"]))
    else {
        return Limits::default();
    };
    let label = match data["limit_reset"].as_str() {
        Some(period) => format!("{period} key limit"),
        None => "key limit".to_string(),
    };
    (Vec::new(), vec![dollars(&label, left, Some(limit))])
}

fn parse_openrouter_credits(v: &Value) -> Limits {
    let data = &v["data"];
    let balances = match (number(&data["total_credits"]), number(&data["total_usage"])) {
        (Some(bought), Some(spent)) => vec![dollars("credits", bought - spent, None)],
        _ => Vec::new(),
    };
    (Vec::new(), balances)
}

fn parse_deepseek(v: &Value) -> Limits {
    let infos = v["balance_infos"].as_array().map_or(&[][..], Vec::as_slice);
    let balances = infos
        .iter()
        .filter_map(|info| {
            Some(AccountBalance {
                label: "balance".to_string(),
                remaining: number(&info["total_balance"])?,
                limit: None,
                currency: info["currency"].as_str()?.to_string(),
            })
        })
        .collect();
    (Vec::new(), balances)
}

fn parse_moonshot(v: &Value) -> Limits {
    let left = number(&v["data"]["available_balance"]);
    let balances = left.map(|left| dollars("balance", left, None));
    (Vec::new(), balances.into_iter().collect())
}

fn parse_vercel(v: &Value) -> Limits {
    let (mut windows, mut balances) = Limits::default();
    let pass = &v["token_pass"];
    let window = &pass["window"];
    if let (Some(used), Some(limit)) = (number(&window["used"]), number(&window["limit"])) {
        if limit > 0.0 {
            windows.push(RateLimitWindow {
                label: "Token Pass window".to_string(),
                used_percent: (used / limit * 100.0).clamp(0.0, 100.0),
                window_minutes: None,
                resets_at: time(&window["resets_at"]),
            });
        }
    }
    if let Some(left) = number(&pass["remaining"]) {
        balances.push(dollars("Token Pass", left, None));
    }
    if let Some(left) = number(&v["balance"]) {
        balances.push(dollars("credits", left, None));
    }
    (windows, balances)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider(id: &str) -> &'static Provider {
        PROVIDERS.iter().find(|p| p.id == id).unwrap()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn ollama_windows_report_what_is_used() {
        // The answer for a session/weekly plan.
        let (windows, balances) = parse_ollama(&json!({
            "included": {
                "session": {"remaining_percent": 98.5, "resets_at": "2026-12-22T04:00:00Z"},
                "weekly": {"remaining_percent": 40, "resets_at": "2026-12-28T00:00:00Z"}
            },
            "purchased": {"balance_usd": 0}
        }));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label, "5-hour");
        assert_eq!(windows[0].used_percent, 1.5);
        assert_eq!(windows[0].resets_at, Some(1_797_912_000));
        assert_eq!(windows[1].label, "weekly");
        assert_eq!(windows[1].used_percent, 60.0);
        // No credits were ever bought, so there is no row about them.
        assert!(balances.is_empty());
    }

    #[test]
    fn ollama_dollar_plans_report_the_allowance_and_credits() {
        let (windows, balances) = parse_ollama(&json!({
            "included": {
                "balance_usd": 72.5,
                "allowance_usd": 100,
                "period": {"from": "2026-09-15T09:30:00Z", "until": "2026-10-15T09:30:00Z"}
            },
            "purchased": {"balance_usd": 12}
        }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "plan allowance");
        assert!((windows[0].used_percent - 27.5).abs() < 1e-9);
        assert_eq!(
            balances,
            vec![
                dollars("plan allowance", 72.5, Some(100.0)),
                dollars("purchased credits", 12.0, None),
            ]
        );
    }

    #[test]
    fn codex_windows_are_labelled_by_length() {
        let (windows, _) = parse_codex(&json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {"used_percent": 12, "limit_window_seconds": 18000,
                                   "reset_after_seconds": 60, "reset_at": 1_797_912_000},
                "secondary_window": null
            }
        }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "5-hour");
        assert_eq!(windows[0].used_percent, 12.0);
        assert_eq!(windows[0].resets_at, Some(1_797_912_000));
    }

    #[test]
    fn balance_providers_report_money_left() {
        let deepseek = parse_deepseek(&json!({
            "is_available": true,
            "balance_infos": [{"currency": "CNY", "total_balance": "110.00",
                               "granted_balance": "10.00", "topped_up_balance": "100.00"}]
        }));
        assert_eq!(deepseek.1[0].remaining, 110.0);
        assert_eq!(deepseek.1[0].currency, "CNY");

        let moonshot = parse_moonshot(&json!({"code": 0, "data": {"available_balance": 49.5}}));
        assert_eq!(moonshot.1, vec![dollars("balance", 49.5, None)]);

        let vercel = parse_vercel(&json!({
            "balance": "95.50",
            "token_pass": {"remaining": "8", "window": {"limit": "4", "used": "1",
                           "resets_at": "2026-12-22T04:00:00.000Z"}},
            "total_used": "4.50"
        }));
        assert_eq!(vercel.0[0].used_percent, 25.0);
        assert_eq!(vercel.0[0].resets_at, Some(1_797_912_000));
        assert_eq!(
            vercel.1,
            vec![
                dollars("Token Pass", 8.0, None),
                dollars("credits", 95.5, None)
            ]
        );
        // A team without a pass has a null there.
        let plain = parse_vercel(&json!({"balance": "1", "token_pass": null}));
        assert!(plain.0.is_empty());
        assert_eq!(plain.1.len(), 1);
    }

    #[test]
    fn openrouter_key_without_a_cap_falls_through_to_credits() {
        let capped = parse_openrouter_key(&json!({
            "data": {"limit": 20, "limit_remaining": 5, "limit_reset": "monthly"}
        }));
        assert_eq!(
            capped.1,
            vec![dollars("monthly key limit", 5.0, Some(20.0))]
        );

        let uncapped = parse_openrouter_key(&json!({
            "data": {"limit": null, "limit_remaining": null, "limit_reset": null}
        }));
        assert!(uncapped.0.is_empty() && uncapped.1.is_empty());

        let credits = parse_openrouter_credits(&json!({
            "data": {"total_credits": 100.5, "total_usage": 25.5}
        }));
        assert_eq!(credits.1, vec![dollars("credits", 75.0, None)]);
    }

    #[test]
    fn an_unexpected_answer_is_no_reading() {
        for v in [json!(null), json!([]), json!({"error": "nope"})] {
            for p in PROVIDERS {
                for (_, parse) in p.sources {
                    let (windows, balances) = parse(&v);
                    assert!(windows.is_empty() && balances.is_empty(), "{}", p.id);
                }
            }
        }
    }

    #[test]
    fn stored_key_wins_over_the_environment() {
        let ollama = provider("ollama-cloud");
        let env = |name: &str| (name == "OLLAMA_API_KEY").then(|| "from-env".to_string());

        let auth = json!({"ollama-cloud": {"type": "api_key", "key": "stored"}});
        let found = credential(ollama, &auth, env, 0).ok().unwrap();
        assert_eq!(found.token, "stored");

        let found = credential(ollama, &json!({}), env, 0).ok().unwrap();
        assert_eq!(found.token, "from-env");

        assert!(credential(ollama, &json!({}), no_env, 0).is_err());
    }

    #[test]
    fn key_references_resolve_but_commands_do_not_run() {
        let env = |name: &str| (name == "MY_KEY").then(|| "secret".to_string());
        assert_eq!(resolve_key("plain", env).as_deref(), Some("plain"));
        assert_eq!(resolve_key("$MY_KEY", env).as_deref(), Some("secret"));
        assert_eq!(resolve_key("${MY_KEY}", env).as_deref(), Some("secret"));
        assert_eq!(resolve_key("$OTHER", env), None);
        assert_eq!(resolve_key("a-$MY_KEY", env), None);
        assert_eq!(resolve_key("!op read key", env), None);
        assert_eq!(resolve_key("", env), None);

        // A credential's own `env` beats the process environment.
        let auth = json!({"ollama-cloud":
            {"type": "api_key", "key": "$MY_KEY", "env": {"MY_KEY": "own"}}});
        let found = credential(provider("ollama-cloud"), &auth, env, 0);
        assert_eq!(found.ok().unwrap().token, "own");
    }

    #[test]
    fn subscription_logins_must_be_current() {
        let codex = provider("openai-codex");
        let auth = json!({"openai-codex": {"type": "oauth", "access": "tok", "refresh": "r",
                                           "expires": 1_000, "accountId": "acct"}});
        let found = credential(codex, &auth, no_env, 999).ok().unwrap();
        assert_eq!(found.token, "tok");
        assert_eq!(found.account_id.as_deref(), Some("acct"));
        let expired = credential(codex, &auth, no_env, 1_000).err().unwrap();
        assert!(expired.contains("expired"), "{expired}");

        // An Anthropic API key has no subscription windows to ask for.
        let auth = json!({"anthropic": {"type": "api_key", "key": "sk"}});
        assert!(credential(provider("anthropic"), &auth, no_env, 0).is_err());
    }

    #[test]
    fn a_custom_endpoint_keeps_its_key_to_itself() {
        let models = r#"{
            // a proxy
            "providers": {"openrouter": {"baseUrl": "https://proxy.example/v1"},
                          "deepseek": {"models": []}}
        }"#;
        assert!(has_custom_endpoint(models, "openrouter"));
        assert!(!has_custom_endpoint(models, "deepseek"));
        assert!(!has_custom_endpoint("", "openrouter"));
    }

    #[test]
    fn unknown_provider_says_so() {
        let reason = account_usage("some-local-llm").err().unwrap();
        assert!(reason.contains("some-local-llm"), "{reason}");
    }
}
