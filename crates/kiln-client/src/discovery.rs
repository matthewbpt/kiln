//! Finding the user's other machines (Kiln-only): Tailscale peers (`tailscale status --json`)
//! and hosts from `~/.ssh/config` and `~/.ssh/known_hosts` (read as T3's desktop app reads them
//! for SSH environments, `packages/ssh/src/config.ts`), each probed at
//! `GET /.well-known/t3/environment` on the usual ports with a short timeout. A machine that also
//! answers Kiln's access-request route is Kiln; the rest are T3.
//!
//! Nothing here runs the real `tailscale` CLI or reads the real home unless asked:
//! [`DiscoveryOptions`] names both, so tests pass fakes.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

/// Where a machine was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    /// A Tailscale peer, by its node name.
    Tailscale { node: String },
    /// A `Host` alias in `~/.ssh/config`.
    SshConfig { alias: String },
    /// A host in `~/.ssh/known_hosts`.
    KnownHosts,
}

/// A host worth probing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub host: String,
    /// A MagicDNS name that may serve HTTPS on 443 (`tailscale serve`, or a Kiln server that is
    /// its own tailnet device), probed before `host`'s ports.
    pub https_name: Option<String>,
    pub found: Found,
}

/// A machine that answered as a T3 environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredMachine {
    /// The origin it answered at (`http://host:port`).
    pub url: String,
    pub environment_id: String,
    pub label: String,
    /// Kiln answers its access-request route; T3 does not.
    pub kiln: bool,
    /// Kiln only: whether it takes access requests now ("Allow access requests" is on).
    pub accepts_access_requests: bool,
    pub found: Found,
}

/// `tailscale status --json`'s output, or `None` when Tailscale is not installed or not up.
pub type TailscaleStatus = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone)]
pub struct DiscoveryOptions {
    /// Ports to probe on each host.
    pub ports: Vec<u16>,
    /// Per probe.
    pub timeout: Duration,
    pub tailscale: TailscaleStatus,
    /// The home whose `.ssh` folder is read; `None` reads none.
    pub ssh_home: Option<PathBuf>,
    /// Left out of the results: this machine.
    pub own_environment_id: Option<String>,
}

/// T3's port, then Kiln's desktop port.
pub const DEFAULT_PORTS: [u16; 2] = [3773, 3774];

impl DiscoveryOptions {
    /// The real sources: the `tailscale` CLI if installed, and the user's `~/.ssh`.
    pub fn system() -> Self {
        DiscoveryOptions {
            ports: DEFAULT_PORTS.to_vec(),
            timeout: Duration::from_millis(1500),
            tailscale: Arc::new(run_tailscale_status),
            ssh_home: std::env::var_os("HOME").map(PathBuf::from),
            own_environment_id: None,
        }
    }
}

/// Runs `tailscale status --json` (macOS app bundles it under `/Applications` too), or `None`.
fn run_tailscale_status() -> Option<String> {
    let candidates = [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ];
    candidates.iter().find_map(|cli| {
        let output = std::process::Command::new(cli)
            .args(["status", "--json"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    })
}

// --- Tailscale ------------------------------------------------------------------------------

/// The online peers in `tailscale status --json`, as `(node name, address)`: the first IPv4
/// Tailscale address, else the MagicDNS name.
pub fn tailscale_peers(status: &str) -> Vec<Candidate> {
    let Ok(status) = serde_json::from_str::<Value>(status) else {
        return Vec::new();
    };
    let mut peers: Vec<Candidate> = status["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|peers| peers.values())
        .filter(|peer| peer["Online"].as_bool() != Some(false))
        .filter_map(|peer| {
            let node = peer["HostName"]
                .as_str()
                .filter(|n| !n.is_empty())
                .or_else(|| peer["DNSName"].as_str())?
                .to_owned();
            let ip = peer["TailscaleIPs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
                .map(str::to_owned);
            let dns = peer["DNSName"]
                .as_str()
                .map(|d| d.trim_end_matches('.').to_owned())
                .filter(|d| !d.is_empty());
            Some(Candidate {
                host: ip.or(dns.clone())?,
                https_name: dns,
                found: Found::Tailscale { node },
            })
        })
        .collect();
    peers.sort_by(|a, b| a.host.cmp(&b.host));
    peers
}

// --- SSH config (after `packages/ssh/src/config.ts`) ----------------------------------------

/// One line's keyword (lowercased) and its arguments, split as OpenSSH splits them. `None`
/// arguments: the quoting is broken, so the line's meaning is unknown.
fn parse_line(line: &str) -> Option<(String, Option<Vec<String>>)> {
    let line = line.trim_end_matches([' ', '\t', '\r', '\x0c']);
    let line = line.trim_start_matches([' ', '\t', '\r']);
    let end = line.find([' ', '\t', '\r', '=']).unwrap_or(line.len());
    if end == 0 {
        return None;
    }
    let directive = line[..end].to_lowercase();
    let rest = line[end..].trim_start_matches([' ', '\t', '\r']);
    let rest = rest
        .strip_prefix('=')
        .unwrap_or(rest)
        .trim_start_matches([' ', '\t', '\r']);
    let mut args = Vec::new();
    let mut token: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        let next = chars.peek().copied();
        let escaped =
            matches!(next, Some('"' | '\'' | '\\')) || (quote.is_none() && next == Some(' '));
        if c == '\\' && escaped {
            token.get_or_insert_default().push(next.unwrap());
            chars.next();
        } else if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                token.get_or_insert_default().push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
            token.get_or_insert_default();
        } else if c == ' ' || c == '\t' {
            if let Some(t) = token.take() {
                args.push(t);
            }
        } else if c == '#' && token.is_none() {
            break;
        } else {
            token.get_or_insert_default().push(c);
        }
    }
    if quote.is_some() {
        return Some((directive, None));
    }
    if let Some(t) = token {
        args.push(t);
    }
    Some((directive, Some(args)))
}

fn has_pattern(value: &str) -> bool {
    value.contains(['*', '?']) || value.starts_with('!')
}

/// `*` and `?` globbing, on characters.
fn glob_matches(pattern: &str, value: &str) -> bool {
    fn go(p: &[char], v: &[char]) -> bool {
        match (p.first(), v.first()) {
            (None, None) => true,
            (Some('*'), _) => go(&p[1..], v) || (!v.is_empty() && go(p, &v[1..])),
            (Some('?'), Some(_)) => go(&p[1..], &v[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &v[1..]),
            _ => false,
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let v: Vec<char> = value.chars().collect();
    go(&p, &v)
}

fn matches_host(alias: &str, patterns: &[String]) -> bool {
    let mut matched = false;
    for pattern in patterns {
        let (negated, pattern) = match pattern.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, pattern.as_str()),
        };
        if pattern == "*" || glob_matches(pattern, alias) {
            if negated {
                return false;
            }
            matched = true;
        }
    }
    matched
}

/// A `HostName` line and the `Host` conditions it sits under (`None`: a `Match` block or a
/// broken line, which may apply to anything). `value: None`: unknown.
struct HostNameRule {
    conditions: Vec<Option<Vec<String>>>,
    value: Option<String>,
}

struct SshConfigWalk<'a> {
    home: &'a Path,
    read: &'a dyn Fn(&Path) -> Option<String>,
    list: &'a dyn Fn(&Path) -> Vec<String>,
    visited: HashSet<PathBuf>,
    aliases: Vec<String>,
    rules: Vec<HostNameRule>,
}

impl SshConfigWalk<'_> {
    fn file(&mut self, path: &Path, inherited: &[Option<Vec<String>>]) {
        if !self.visited.insert(path.to_path_buf()) {
            // Never reuse a file's rules under a different Include context.
            self.rules.push(HostNameRule {
                conditions: vec![None],
                value: None,
            });
            return;
        }
        let Some(text) = (self.read)(path) else {
            return;
        };
        let mut condition: Option<Vec<String>> = Some(vec!["*".into()]);
        for line in text.lines() {
            let Some((directive, args)) = parse_line(line) else {
                continue;
            };
            let mut conditions = inherited.to_vec();
            conditions.push(condition.clone());
            match directive.as_str() {
                "host" => {
                    for alias in args.iter().flatten() {
                        if !alias.is_empty() && !has_pattern(alias) && !self.aliases.contains(alias)
                        {
                            self.aliases.push(alias.clone());
                        }
                    }
                    condition = args;
                }
                "match" => condition = None,
                "hostname" => self.rules.push(HostNameRule {
                    conditions,
                    value: args.filter(|a| a.len() == 1).map(|mut a| a.remove(0)),
                }),
                "include" => {
                    let Some(patterns) = args else {
                        self.rules.push(HostNameRule {
                            conditions,
                            value: None,
                        });
                        continue;
                    };
                    for pattern in patterns {
                        for included in self.expand(&pattern) {
                            self.file(&included, &conditions);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// An Include pattern's files: relative to `~/.ssh`, `~` expanded, `*`/`?` in the last
    /// part only (sorted).
    fn expand(&self, pattern: &str) -> Vec<PathBuf> {
        let expanded = match pattern.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                format!("{}{rest}", self.home.display())
            }
            _ => pattern.to_owned(),
        };
        let path = Path::new(&expanded);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.home.join(".ssh").join(path)
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !name.contains(['*', '?']) {
            return vec![path];
        }
        let dir = path.parent().unwrap_or(Path::new("/"));
        let mut entries: Vec<_> = (self.list)(dir)
            .into_iter()
            .filter(|entry| !entry.starts_with('.') || name.starts_with('.'))
            .filter(|entry| glob_matches(&name, entry))
            .map(|entry| dir.join(entry))
            .collect();
        entries.sort();
        entries
    }

    /// The first `HostName` that applies to `alias`, with `%h` filled in; `None` when unknown.
    fn hostname(&self, alias: &str) -> Option<String> {
        for rule in &self.rules {
            let applies = rule.conditions.iter().all(|condition| match condition {
                Some(patterns) => matches_host(alias, patterns),
                None => true,
            });
            if !applies {
                continue;
            }
            if rule.conditions.iter().any(Option::is_none) {
                return None;
            }
            let value = rule.value.as_ref()?;
            if value.contains('$') || value.replace("%h", "").contains('%') {
                return None;
            }
            return Some(value.replace("%h", alias));
        }
        None
    }
}

/// The hosts in `~/.ssh/config` (and what it includes) and `~/.ssh/known_hosts`: each `Host`
/// alias without a pattern, at its `HostName`, then known hosts no alias already names. `read`
/// and `list` read a file and a folder, so tests need no real home.
pub fn ssh_hosts(
    home: &Path,
    read: &dyn Fn(&Path) -> Option<String>,
    list: &dyn Fn(&Path) -> Vec<String>,
) -> Vec<Candidate> {
    let mut walk = SshConfigWalk {
        home,
        read,
        list,
        visited: HashSet::new(),
        aliases: Vec::new(),
        rules: Vec::new(),
    };
    walk.file(&home.join(".ssh").join("config"), &[]);
    let mut hosts = Vec::new();
    let mut named = HashSet::new();
    for alias in &walk.aliases {
        let hostname = walk.hostname(alias);
        named.insert(alias.to_lowercase());
        if let Some(h) = &hostname {
            named.insert(h.to_lowercase());
        }
        hosts.push(Candidate {
            host: hostname.unwrap_or_else(|| alias.clone()),
            https_name: None,
            found: Found::SshConfig {
                alias: alias.clone(),
            },
        });
    }
    if let Some(known) = read(&home.join(".ssh").join("known_hosts")) {
        for host in known_hosts(&known) {
            if named.insert(host.to_lowercase()) {
                hosts.push(Candidate {
                    host,
                    https_name: None,
                    found: Found::KnownHosts,
                });
            }
        }
    }
    hosts
}

/// The plain host names in a `known_hosts` file (`parseKnownHosts`): hashed entries, patterns
/// and markers are skipped; `[host]:port` gives its host.
pub fn known_hosts(text: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("@cert-authority")
            .map_or(line, str::trim_start);
        let field = line.split_whitespace().next().unwrap_or_default();
        if field.is_empty() || field.starts_with('|') || field.starts_with('@') {
            continue;
        }
        for raw in field.split(',') {
            let raw = raw.trim();
            let host = match raw.strip_prefix('[').and_then(|r| r.split_once("]:")) {
                Some((host, _port)) => host.to_owned(),
                None if raw.matches(':').count() == 1 => raw.split(':').next().unwrap().to_owned(),
                None => raw.to_owned(),
            };
            if !host.is_empty() && !has_pattern(&host) && !hosts.contains(&host) {
                hosts.push(host);
            }
        }
    }
    hosts.sort();
    hosts
}

// --- probing ----------------------------------------------------------------------------------

/// Kiln's access-request route: a `GET` says whether this is Kiln and whether it takes requests.
pub const ACCESS_REQUEST_ROUTE: &str = "/api/kiln/peer-link/access-requests";

/// Where to probe `candidate`, in order of preference: its HTTPS name, then each port.
fn origins(candidate: &Candidate, ports: &[u16]) -> Vec<String> {
    candidate
        .https_name
        .iter()
        .map(|name| format!("https://{name}"))
        .chain(ports.iter().map(|port| origin(&candidate.host, *port)))
        .collect()
}

fn origin(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

/// Asks `url` whether it is a T3 environment, and whether it is Kiln.
pub async fn probe(
    http: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Option<(String, String, bool, bool)> {
    let descriptor: Value = http
        .get(format!("{url}/.well-known/t3/environment"))
        .timeout(timeout)
        .send()
        .await
        .ok()
        .filter(|r| r.status().is_success())?
        .json()
        .await
        .ok()?;
    let id = descriptor["environmentId"].as_str()?.to_owned();
    let label = descriptor["label"].as_str().unwrap_or(&id).to_owned();
    let kiln = match http
        .get(format!("{url}{ACCESS_REQUEST_ROUTE}"))
        .timeout(timeout)
        .send()
        .await
    {
        // A real T3 may answer any path (its web app), so only Kiln's own answer counts.
        Ok(response) if response.status().is_success() => response
            .json::<Value>()
            .await
            .ok()
            .filter(|k| k["kiln"] == true),
        _ => None,
    };
    let accepts = kiln
        .as_ref()
        .and_then(|k| k["acceptsAccessRequests"].as_bool())
        .unwrap_or(false);
    Some((id, label, kiln.is_some(), accepts))
}

/// Every machine the sources name that answers as an environment, once per environment (the
/// first source wins: Tailscale, then SSH config, then known hosts), this one left out.
pub async fn discover(options: &DiscoveryOptions) -> Vec<DiscoveredMachine> {
    let mut candidates = Vec::new();
    let tailscale = options.tailscale.clone();
    if let Ok(Some(status)) = tokio::task::spawn_blocking(move || tailscale()).await {
        candidates.extend(tailscale_peers(&status));
    }
    if let Some(home) = &options.ssh_home {
        candidates.extend(ssh_hosts(
            home,
            &|path| std::fs::read_to_string(path).ok(),
            &|dir| {
                std::fs::read_dir(dir)
                    .map(|entries| {
                        entries
                            .filter_map(|e| e.ok())
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default()
            },
        ));
    }
    discover_among(options, candidates).await
}

/// [`discover`] over given candidates.
pub async fn discover_among(
    options: &DiscoveryOptions,
    candidates: Vec<Candidate>,
) -> Vec<DiscoveredMachine> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default();
    let mut seen_hosts = HashSet::new();
    let probes: Vec<_> = candidates
        .into_iter()
        .filter(|c| seen_hosts.insert(c.host.to_lowercase()))
        .flat_map(|candidate| {
            origins(&candidate, &options.ports)
                .into_iter()
                .map(move |url| (candidate.clone(), url))
        })
        .map(|(candidate, url)| {
            let http = http.clone();
            async move {
                probe(&http, &url, options.timeout).await.map(
                    |(environment_id, label, kiln, accepts)| DiscoveredMachine {
                        url,
                        environment_id,
                        label,
                        kiln,
                        accepts_access_requests: accepts,
                        found: candidate.found,
                    },
                )
            }
        })
        .collect();
    let answered = futures::future::join_all(probes).await;
    let mut machines: BTreeMap<String, DiscoveredMachine> = BTreeMap::new();
    let mut order = Vec::new();
    for machine in answered.into_iter().flatten() {
        if options.own_environment_id.as_deref() == Some(machine.environment_id.as_str()) {
            continue;
        }
        if !machines.contains_key(&machine.environment_id) {
            order.push(machine.environment_id.clone());
            machines.insert(machine.environment_id.clone(), machine);
        }
    }
    order
        .into_iter()
        .filter_map(|id| machines.remove(&id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailscale_status_gives_online_peers_at_their_ipv4_address() {
        let status = r#"{
            "Self": {"HostName": "mac", "TailscaleIPs": ["100.64.0.1"]},
            "Peer": {
                "nodekey:a": {"HostName": "linux-box", "DNSName": "linux-box.tail1.ts.net.",
                              "TailscaleIPs": ["fd7a:115c::5", "100.64.0.5"], "Online": true},
                "nodekey:b": {"HostName": "phone", "TailscaleIPs": ["100.64.0.9"], "Online": false},
                "nodekey:c": {"HostName": "", "DNSName": "nas.tail1.ts.net.", "TailscaleIPs": []}
            }
        }"#;
        assert_eq!(
            tailscale_peers(status),
            [
                Candidate {
                    host: "100.64.0.5".into(),
                    https_name: Some("linux-box.tail1.ts.net".into()),
                    found: Found::Tailscale {
                        node: "linux-box".into()
                    }
                },
                Candidate {
                    host: "nas.tail1.ts.net".into(),
                    https_name: Some("nas.tail1.ts.net".into()),
                    found: Found::Tailscale {
                        node: "nas.tail1.ts.net.".into()
                    }
                },
            ]
        );
        assert!(tailscale_peers("not json").is_empty());
    }

    /// A Kiln server with built-in Tailscale is a device of its own that answers only on
    /// `https://<name>.ts.net`: a tailnet peer is tried there first, then on the usual ports.
    #[test]
    fn a_tailnet_peer_is_probed_at_its_https_name_first() {
        let peer = Candidate {
            host: "100.64.0.5".into(),
            https_name: Some("kiln.tail1.ts.net".into()),
            found: Found::Tailscale {
                node: "kiln".into(),
            },
        };
        assert_eq!(
            origins(&peer, &[3773, 3774]),
            [
                "https://kiln.tail1.ts.net",
                "http://100.64.0.5:3773",
                "http://100.64.0.5:3774"
            ]
        );
        let ssh = Candidate {
            host: "devbox.lan".into(),
            https_name: None,
            found: Found::KnownHosts,
        };
        assert_eq!(origins(&ssh, &[3774]), ["http://devbox.lan:3774"]);
    }

    #[test]
    fn ssh_config_aliases_resolve_their_hostname_through_includes_and_known_hosts_fill_in() {
        let home = Path::new("/home/u");
        let files: BTreeMap<PathBuf, &str> = [
            (
                home.join(".ssh/config"),
                "Include conf.d/*\n\
                 Host devbox build\n  HostName %h.lan\n\
                 Host vps\n  HostName = \"203.0.113.7\" # the VPS\n\
                 Host *.internal !skip\n  User me\n\
                 Match host weird\n  HostName nope\n\
                 Host late\n",
            ),
            (
                home.join(".ssh/conf.d/work"),
                "Host work-box\n  HostName 10.0.0.8\n",
            ),
            (
                home.join(".ssh/known_hosts"),
                "vps,203.0.113.7 ssh-ed25519 AAAA\n\
                 [git.example]:2222 ssh-rsa AAAA\n\
                 |1|hashed= ssh-rsa AAAA\n\
                 *.wild ssh-rsa AAAA\n",
            ),
        ]
        .into_iter()
        .collect();
        let read = |p: &Path| files.get(p).map(|s| s.to_string());
        let list = |d: &Path| {
            files
                .keys()
                .filter(|p| p.parent() == Some(d))
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        let hosts: Vec<(String, Found)> = ssh_hosts(home, &read, &list)
            .into_iter()
            .map(|c| (c.host, c.found))
            .collect();
        let alias = |a: &str| Found::SshConfig { alias: a.into() };
        assert_eq!(
            hosts,
            [
                ("10.0.0.8".into(), alias("work-box")),
                ("devbox.lan".into(), alias("devbox")),
                ("build.lan".into(), alias("build")),
                ("203.0.113.7".into(), alias("vps")),
                // After a Match block, nothing is certain.
                ("late".into(), alias("late")),
                ("git.example".into(), Found::KnownHosts),
            ]
        );
    }

    #[test]
    fn known_hosts_lines_name_plain_hosts_only() {
        assert_eq!(
            known_hosts("a.example,1.2.3.4 k\n@cert-authority *.x k\n# c\n[b.example]:22 k\n"),
            ["1.2.3.4", "a.example", "b.example"]
        );
    }
}
