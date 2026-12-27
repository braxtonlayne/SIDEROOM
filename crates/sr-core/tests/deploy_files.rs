//! XC-OPS-001: static end-to-end checks of the production deployment files.
//!
//! There is no Docker on the build machines, so `deploy/compose/prod.yml`, its env file, the Caddyfile and
//! the systemd units cannot be started here. These tests do what can be done without a container runtime:
//!
//! * the `sr-server` environment of the compose file is fed through the **real** config loader (so a
//!   misspelled key, a wrong type or a value the server rejects fails the build instead of the first boot),
//! * every variable the compose file requires is in `.env.prod.example`,
//! * services, volumes, bind mounts and `depends_on` agree with each other,
//! * only Caddy (and Grafana on loopback) publish ports,
//! * the WAL archiving settings point at scripts that exist,
//! * the systemd units reference scripts and subcommands that exist, and every timer has its service.
//!
//! The YAML is read line by line (the file keeps to a plain two-space layout; a test pins that), which
//! avoids a YAML dependency for one file.

use sr_core::config::{Config, with_raw_env_text};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

/// `KEY=VALUE` lines of an env file.
fn env_file(rel: &str) -> BTreeMap<String, String> {
    read(rel)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

/// One service of the compose file: its raw lines (without the service header).
struct Service {
    lines: Vec<String>,
}

impl Service {
    /// Lines of a direct child section such as `environment:` or `volumes:` (until indentation drops back).
    fn section(&self, name: &str) -> Vec<String> {
        let header = format!("    {name}:");
        let mut out = Vec::new();
        let mut inside = false;
        for l in &self.lines {
            if l.starts_with(&header) {
                inside = true;
                // `depends_on: [a, b]` and `key: value` carry their content on the header line.
                let rest = l[header.len()..].trim();
                if !rest.is_empty() {
                    out.push(rest.to_owned());
                }
                continue;
            }
            if inside {
                if l.starts_with("      ") || l.trim().is_empty() {
                    out.push(l.trim().to_owned());
                } else {
                    inside = false;
                }
            }
        }
        out.into_iter().filter(|l| !l.is_empty()).collect()
    }

    fn scalar(&self, name: &str) -> Option<String> {
        let prefix = format!("    {name}:");
        self.lines
            .iter()
            .find_map(|l| l.strip_prefix(&prefix))
            .map(|v| v.trim().trim_matches('"').to_owned())
    }
}

struct Compose {
    services: BTreeMap<String, Service>,
    volumes: BTreeSet<String>,
    text: String,
}

fn compose() -> Compose {
    let text = read("deploy/compose/prod.yml");
    let mut services: BTreeMap<String, Service> = BTreeMap::new();
    let mut volumes = BTreeSet::new();
    let mut top = String::new();
    let mut current: Option<String> = None;
    for raw in text.lines() {
        let line = raw.split(" #").next().unwrap_or(raw).trim_end().to_owned();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        assert!(
            !line.contains('\t'),
            "prod.yml must be indented with spaces: {raw:?}"
        );
        if !line.starts_with(' ') {
            top = line.trim_end_matches(':').to_owned();
            current = None;
            continue;
        }
        match top.as_str() {
            "services" => {
                if line.starts_with("  ") && !line.starts_with("   ") {
                    let name = line.trim().trim_end_matches(':').to_owned();
                    services.insert(name.clone(), Service { lines: Vec::new() });
                    current = Some(name);
                } else if let Some(c) = &current {
                    services.get_mut(c).unwrap().lines.push(line);
                }
            }
            "volumes" => {
                volumes.insert(line.trim().trim_end_matches(':').to_owned());
            }
            _ => {}
        }
    }
    Compose {
        services,
        volumes,
        text,
    }
}

/// `${NAME}`, `${NAME:?msg}`, `${NAME:-default}` occurrences in a string.
fn substitutions(s: &str) -> Vec<(String, Option<String>, bool)> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        let after = &rest[i + 2..];
        let Some(end) = after.find('}') else { break };
        let body = &after[..end];
        let (name, default, required) = if let Some((n, _)) = body.split_once(":?") {
            (n, None, true)
        } else if let Some((n, d)) = body.split_once(":-") {
            (n, Some(d.to_owned()), false)
        } else {
            (body, None, false)
        };
        out.push((name.to_owned(), default, required));
        rest = &after[end + 1..];
    }
    out
}

/// Expand compose substitutions from the env example; secrets that still say CHANGE_ME get a valid
/// stand-in, exactly as an operator would have to fill them in.
fn expand(s: &str, env: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let end = after.find('}').expect("unterminated ${");
        let body = &after[..end];
        let name = body.split([':', '-', '?']).next().unwrap();
        let default = body.split_once(":-").map(|(_, d)| d.to_owned());
        let value = env
            .get(name)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .map(|v| {
                if v == "CHANGE_ME" {
                    if name == "SR_SECRET_KEY" {
                        "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
                    } else {
                        "changed-secret"
                    }
                } else {
                    v
                }
            })
            .map(str::to_owned)
            .or(default)
            .unwrap_or_default();
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

#[test]
fn the_compose_file_keeps_the_layout_these_tests_read() {
    let c = compose();
    for s in ["postgres", "garage", "sr-server", "caddy"] {
        assert!(c.services.contains_key(s), "prod.yml lost the {s} service");
    }
    assert!(c.text.contains("\nname: sideroom"));
}

#[test]
fn every_required_variable_is_in_the_env_example() {
    let env = env_file("deploy/compose/.env.prod.example");
    let c = compose();
    let mut missing = Vec::new();
    for (name, default, _) in substitutions(&c.text) {
        if default.is_none() && !env.contains_key(&name) {
            missing.push(name);
        }
    }
    assert!(
        missing.is_empty(),
        ".env.prod.example does not define: {missing:?}"
    );
    // Every secret an operator must change is marked, and nothing else pretends to be one.
    for k in [
        "POSTGRES_PASSWORD",
        "SR_SECRET_KEY",
        "GARAGE_ACCESS_KEY",
        "GARAGE_SECRET_KEY",
    ] {
        assert_eq!(env.get(k).map(String::as_str), Some("CHANGE_ME"), "{k}");
    }
}

/// The `sr-server` environment, expanded the way compose would, becomes a real [`Config`].
#[test]
fn the_server_environment_loads_through_the_real_config_loader() {
    let env = env_file("deploy/compose/.env.prod.example");
    let c = compose();
    let server = &c.services["sr-server"];
    let mut pairs: Vec<(String, String)> = Vec::new();
    for l in server.section("environment") {
        let (k, v) = l.split_once(':').expect("KEY: value");
        // Read from the process environment by sr-server's payments module, not by the config loader (M-02).
        // SR_PEERTUBE_HOSTS and SR_MEDIA_HOSTS likewise, by the unfurler and the party resolver (PRF-UNF-001); the
        // SR_CSP_* origins by the web gate at start (SEC-AUD-210).
        if k.trim().starts_with("SR_PAYMENTS_")
            || k.trim() == "SR_PEERTUBE_HOSTS"
            || k.trim() == "SR_MEDIA_HOSTS"
            || k.trim().starts_with("SR_CSP_")
        {
            continue;
        }
        let v = expand(v.trim().trim_matches('"'), &env);
        pairs.push((k.trim().to_owned(), v));
    }
    assert!(pairs.len() >= 15, "found only {} variables", pairs.len());

    // figment's Env provider maps SR_A__B to a.b and parses the value like a TOML scalar.
    let mut toml = String::new();
    let mut tables: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (k, v) in &pairs {
        let path = k
            .strip_prefix("SR_")
            .unwrap_or_else(|| panic!("{k} lacks SR_"));
        let path = path.to_lowercase();
        // SR_VOICE__TURN__URLS is [voice.turn] urls: every part but the last names the table.
        let (table, key) = path
            .rsplit_once("__")
            .map(|(t, k)| (t.replace("__", "."), k))
            .unwrap_or_else(|| panic!("{k} must be SR_<SECTION>__<KEY>"));
        let lit = if v == "true" || v == "false" || v.parse::<i64>().is_ok() {
            v.clone()
        } else {
            format!("{v:?}")
        };
        tables
            .entry(table.to_owned())
            .or_default()
            .push((key.to_owned(), lit));
    }
    for (t, kv) in &tables {
        toml.push_str(&format!("[{t}]\n"));
        for (k, v) in kv {
            toml.push_str(&format!("{k} = {v}\n"));
        }
    }

    use figment::providers::Format;
    let figment = Config::figment(None).merge(figment::providers::Toml::string(&toml));
    let cfg = Config::from_figment(&figment).unwrap_or_else(|e| {
        panic!("the production environment is not a valid config: {e}\n{toml}")
    });
    let json = serde_json::to_value(&cfg).unwrap();

    // Every variable must have landed on a field that exists (the config structs ignore unknown keys,
    // so a typo would otherwise pass silently).
    for (k, v) in &pairs {
        let path = k["SR_".len()..].to_lowercase().replace("__", "/");
        let got = json
            .pointer(&format!("/{path}"))
            .unwrap_or_else(|| panic!("{k} sets no field of the server config"));
        let text = match got {
            serde_json::Value::String(s) => s.clone(),
            // A list setting (SR_INGEST__ROOTS) travels as one comma-separated string.
            serde_json::Value::Array(a) => a
                .iter()
                .filter_map(|x| x.as_str())
                .collect::<Vec<_>>()
                .join(","),
            other => other.to_string(),
        };
        assert_eq!(&text, v, "{k} did not reach the config unchanged");
    }

    assert_eq!(cfg.server.public_url, "https://chat.example.org");
    assert!(
        cfg.server.trust_forwarded_for,
        "behind Caddy the server must trust X-Forwarded-For"
    );
    assert!(cfg.database.url.expose().contains("@postgres:5432/"));
    assert!(cfg.storage.endpoint.starts_with("http://garage:"));
}

#[test]
fn services_volumes_and_mounts_agree() {
    let env = env_file("deploy/compose/.env.prod.example");
    let c = compose();
    for (name, s) in &c.services {
        // depends_on targets exist.
        let deps = s.section("depends_on");
        for d in &deps {
            let target = if let Some(inner) = d.strip_prefix('[') {
                inner.trim_end_matches(']').to_owned()
            } else {
                d.split(':')
                    .next()
                    .unwrap()
                    .trim_start_matches("- ")
                    .to_owned()
            };
            for t in target.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                assert!(
                    c.services.contains_key(t),
                    "{name} depends on unknown service {t}"
                );
            }
        }
        // Named volumes are declared; bind mounts exist (or ship as an .example the operator copies).
        for v in s.section("volumes") {
            let spec = expand(v.trim_start_matches("- "), &env);
            let source = spec.split(':').next().unwrap().to_owned();
            if source.starts_with('.') {
                let p = root().join("deploy/compose").join(&source);
                let example = PathBuf::from(format!("{}.example", p.display()));
                assert!(
                    p.exists() || example.exists(),
                    "{name}: bind mount {source} does not exist"
                );
            } else if !source.is_empty() && !source.starts_with('/') {
                assert!(
                    c.volumes.contains(&source),
                    "{name}: volume {source} is not declared under volumes:"
                );
            }
        }
        // Images are pinned to something; only the server image comes from the env file.
        if let Some(img) = s.scalar("image") {
            if img.starts_with("${") {
                assert_eq!(
                    name, "sr-server",
                    "only sr-server takes its image from .env"
                );
            } else {
                let tag = img.split_once(':').map(|(_, t)| t);
                assert!(
                    tag.is_some_and(|t| t != "latest"),
                    "{name}: image {img} needs an explicit tag"
                );
            }
        }
    }
    // Declared volumes are used.
    for vol in &c.volumes {
        assert!(
            c.services.values().any(|s| s
                .section("volumes")
                .iter()
                .any(|v| v.contains(&format!("{vol}:")))),
            "volume {vol} is declared but never mounted"
        );
    }
}

#[test]
fn only_caddy_and_loopback_grafana_publish_ports() {
    let c = compose();
    for (name, s) in &c.services {
        for p in s.section("ports") {
            let p = p.trim_start_matches("- ").trim_matches('"');
            let ok = match name.as_str() {
                "caddy" => matches!(p, "80:80" | "443:443" | "443:443/udp"),
                // The embedded SFU's media range (voice.udp_port_min..max), same numbers on both sides for ICE.
                "sr-server" => p == "50000-50099:50000-50099/udp",
                "grafana" => p.starts_with("127.0.0.1:"),
                _ => false,
            };
            assert!(
                ok,
                "{name} publishes {p}; databases and the app server stay on the compose network"
            );
        }
    }
}

#[test]
fn the_server_has_a_real_healthcheck() {
    let c = compose();
    let hc = c.services["sr-server"].section("healthcheck");
    assert!(!hc.is_empty(), "sr-server lost its healthcheck");
    assert!(
        hc.iter()
            .any(|l| l.contains("sr-server") && l.contains("healthcheck")),
        "the healthcheck must run the server's own `healthcheck` subcommand: {hc:?}"
    );
    let dockerfile = read("deploy/docker/server.Dockerfile");
    assert!(
        dockerfile.contains("HEALTHCHECK") && dockerfile.contains("\"healthcheck\""),
        "the image should carry the same probe"
    );
    // The subcommand exists.
    let main = read("crates/sr-server/src/main.rs");
    assert!(main.contains("Some(\"healthcheck\")"));
}

#[test]
fn the_image_ships_the_operator_tool_the_installer_runs() {
    let dockerfile = read("deploy/docker/server.Dockerfile");
    assert!(
        dockerfile.contains("-p sr-cli"),
        "the image build must compile sr-cli"
    );
    assert!(dockerfile.contains("COPY --from=build /out/sr-cli /usr/local/bin/sr-cli"));
    let install = read("deploy/install.sh");
    assert!(
        install.contains("--entrypoint /usr/local/bin/sr-cli"),
        "install.sh runs sr-cli from the image"
    );
    // Every subcommand the installer calls exists.
    let main = read("crates/sr-cli/src/main.rs");
    for sub in ["Migrate", "Bootstrap", "Storage(StorageCmd)"] {
        assert!(main.contains(sub), "sr-cli lost {sub}");
    }
}

#[test]
fn wal_archiving_points_at_scripts_that_exist() {
    let c = compose();
    let pg = &c.services["postgres"];
    let cmd = pg.section("command").join(" ");
    for needle in [
        "archive_mode=on",
        "wal_level=replica",
        "archive_command=sh /opt/sideroom/scripts/wal-archive.sh",
    ] {
        assert!(
            cmd.contains(needle),
            "postgres command lacks {needle}: {cmd}"
        );
    }
    // archive_command is `script <dir> %p %f` and the dir is the mounted archive volume.
    let ac = cmd.split("archive_command=").nth(1).unwrap();
    let parts: Vec<&str> = ac.split_whitespace().collect();
    assert_eq!(parts[0], "sh");
    assert_eq!(&parts[3..], ["%p", "%f"], "archive_command arguments: {ac}");
    let dir = parts[2];
    let vols = pg.section("volumes");
    assert!(
        vols.iter()
            .any(|v| v.contains(&format!("wal-archive:{dir}"))),
        "the archive directory {dir} is not the wal-archive volume"
    );
    assert!(
        vols.iter()
            .any(|v| v.contains("../scripts:/opt/sideroom/scripts")),
        "the scripts are not mounted into the postgres container"
    );
    for s in [
        "wal-archive.sh",
        "wal-restore.sh",
        "basebackup.sh",
        "pitr-restore.sh",
        "wal-drill.sh",
    ] {
        let body = read(&format!("deploy/scripts/{s}"));
        assert!(body.starts_with("#!/bin/sh"), "{s} must be POSIX sh");
        assert!(body.contains("set -eu"), "{s} must stop on errors");
    }
    // Something must make the volume writable for the postgres user.
    assert!(c.services.contains_key("wal-archive-init"));
    assert!(
        pg.section("depends_on")
            .iter()
            .any(|d| d.contains("wal-archive-init"))
    );
}

#[test]
fn caddy_proxies_what_the_server_serves_and_hides_the_rest() {
    let caddy = read("deploy/compose/caddy/Caddyfile.prod");
    for p in ["/api/*", "/gateway*", "/cdn/*", "/healthz", "/developers/*"] {
        assert!(
            caddy.contains(&format!("handle {p}")),
            "Caddyfile.prod does not proxy {p}"
        );
    }
    // Readiness details and metrics are never public.
    assert!(caddy.contains("handle /internal/*"));
    // SEC-AUD-031: /readyz lists dependency errors. The catch-all proxies every path it is not told about, so the
    // absence of a proxy block is not enough: Caddy must answer it with 404 itself.
    assert!(
        caddy.contains("handle /readyz {\n\t\trespond 404\n\t}"),
        "/readyz lists dependency errors; Caddy must refuse it, not proxy it"
    );
    // Every address the compose file hands Caddy is one it reads.
    for v in ["SR_DOMAIN", "SR_UPSTREAM", "SR_WEB_ROOT"] {
        assert!(
            caddy.contains(&format!("{{${v}")),
            "Caddyfile.prod never uses {v}"
        );
    }
    let c = compose();
    let env: Vec<String> = c.services["caddy"].section("environment");
    for v in ["SR_DOMAIN", "SR_UPSTREAM", "SR_WEB_ROOT"] {
        assert!(
            env.iter().any(|l| l.starts_with(&format!("{v}:"))),
            "the caddy service does not set {v}"
        );
    }
    // The upstream is the server's service name and port.
    let upstream = env.iter().find(|l| l.starts_with("SR_UPSTREAM:")).unwrap();
    assert!(upstream.contains("sr-server:8080"));
}

#[test]
fn the_activities_wildcard_is_an_opt_in_snippet() {
    // The wildcard host needs a DNS-challenge certificate that a default install cannot get. The snippet ships
    // ready to paste (it proxies to sr-server, which serves the activity origin), and the default stays closed.
    let caddy = read("deploy/compose/caddy/Caddyfile.prod");
    assert!(
        !caddy
            .lines()
            .any(|l| l.trim_start().starts_with("*.activities.")),
        "the default Caddyfile must not enable the activities host"
    );
    let snippet = read("deploy/compose/caddy/activities.snippet");
    assert!(snippet.contains("*.activities.{$SR_DOMAIN}"));
    assert!(
        snippet.contains("tls {"),
        "a wildcard host needs a DNS-challenge tls block"
    );
    assert!(snippet.contains("dns "), "name the DNS provider module");
    assert!(snippet.contains("frame-ancestors https://{$SR_DOMAIN}"));
    assert!(
        snippet.contains("reverse_proxy"),
        "sr-server serves the activity origin, so the snippet proxies to it"
    );
    assert!(caddy.contains("activities.snippet"));
}

#[test]
fn systemd_units_reference_things_that_exist() {
    let dir = root().join("deploy/systemd");
    let mut services = BTreeSet::new();
    let mut timers = BTreeSet::new();
    for e in fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        let body = fs::read_to_string(&p).unwrap();
        if let Some(stem) = name.strip_suffix(".service") {
            services.insert(stem.to_owned());
            assert!(
                body.contains("[Unit]") && body.contains("[Service]"),
                "{name}"
            );
            let exec = body
                .lines()
                .find_map(|l| l.strip_prefix("ExecStart="))
                .unwrap_or_else(|| panic!("{name} has no ExecStart"));
            if exec.contains("/deploy/scripts/") {
                let script = exec
                    .split_whitespace()
                    .find(|t| t.contains("/deploy/scripts/"))
                    .unwrap();
                let base = script.rsplit('/').next().unwrap();
                assert!(
                    root().join("deploy/scripts").join(base).exists(),
                    "{name} runs missing script {base}"
                );
            }
            if exec.contains("/scripts/") && !exec.contains("/deploy/scripts/") {
                // Runs inside a container: the script name is what matters.
                let base = exec
                    .split_whitespace()
                    .map(|t| t.trim_matches('"'))
                    .find(|t| t.contains("/opt/sideroom/scripts/"))
                    .and_then(|t| t.rsplit('/').next())
                    .unwrap();
                assert!(
                    root().join("deploy/scripts").join(base).exists(),
                    "{name}: {base}"
                );
            }
            if exec.contains("sr-server") && !exec.contains("docker") {
                let sub = exec.split_whitespace().nth(1).unwrap_or("serve");
                assert!(
                    ["serve", "openapi", "healthcheck"].contains(&sub),
                    "{name}: sr-server has no {sub} subcommand"
                );
            }
        } else if let Some(stem) = name.strip_suffix(".timer") {
            timers.insert(stem.to_owned());
            assert!(body.contains("OnCalendar="), "{name} never fires");
            assert!(body.contains("[Install]"), "{name} cannot be enabled");
        }
    }
    for t in &timers {
        assert!(services.contains(t), "timer {t} has no matching service");
    }
    for s in [
        "sideroom-backup",
        "sideroom-basebackup",
        "sideroom-restore-drill",
    ] {
        assert!(timers.contains(s), "{s} has no timer");
    }
    // The server unit starts what the image's entrypoint starts.
    let unit = fs::read_to_string(dir.join("sr-server.service")).unwrap();
    assert!(unit.contains("ExecStart=/opt/sideroom/bin/sr-server serve"));
}

/// H-48: the ingest folder reaches the server read-only, and the root is the in-container path.
#[test]
fn the_ingest_folder_is_a_read_only_mount_with_a_matching_root() {
    let env = env_file("deploy/compose/.env.prod.example");
    let c = compose();
    let server = &c.services["sr-server"];
    let mounts = server.section("volumes");
    let mount = mounts
        .iter()
        .find(|m| m.contains("/srv/sideroom/ingest"))
        .unwrap_or_else(|| panic!("sr-server has no ingest mount: {mounts:?}"));
    assert!(
        mount.trim_end().ends_with("/srv/sideroom/ingest:ro"),
        "the ingest mount must be read-only: {mount}"
    );
    assert!(mount.contains("${SR_INGEST_DIR:-/srv/sideroom/ingest}"));
    assert_eq!(
        env.get("SR_INGEST_ROOTS").map(String::as_str),
        Some("/srv/sideroom/ingest")
    );
    assert_eq!(
        env.get("SR_INGEST_DIR").map(String::as_str),
        Some("/srv/sideroom/ingest")
    );
    assert!(
        server
            .section("environment")
            .iter()
            .any(|l| l.starts_with("SR_INGEST__ROOTS:") && l.contains("${SR_INGEST_ROOTS:-}")),
        "SR_INGEST__ROOTS must come from SR_INGEST_ROOTS (empty = local folders off)"
    );
}

#[test]
fn electrs_is_an_optional_private_payments_profile_with_default_price_sources() {
    let c = compose();
    let e = &c.services["electrs"];
    assert_eq!(e.section("profiles"), ["[payments]"]);
    assert!(
        c.text.contains("profiles: [payments]"),
        "electrs sits under the payments profile"
    );
    assert!(
        e.section("ports").is_empty(),
        "electrs publishes no port: only the compose network reaches it"
    );
    // D-312: bitcoind stays on the host; the container reaches it through the host gateway.
    assert_eq!(
        e.section("extra_hosts"),
        ["- \"host.docker.internal:host-gateway\""],
        "electrs reaches the host-run bitcoind through extra_hosts"
    );
    assert!(
        e.section("command")
            .iter()
            .any(|l| l.contains("SR_ELECTRS_DAEMON_RPC_ADDR:-host.docker.internal:8332")),
        "electrs defaults to the host's bitcoind RPC port"
    );
    let env = env_file("deploy/compose/.env.prod.example");
    // Off until the operator turns the profile on: donations stay off with an empty endpoint.
    assert_eq!(env["SR_PAYMENTS_ESPLORA_URL"], "");
    assert!(env["SR_PAYMENTS_RATE_SOURCES"].contains("api.coinbase.com"));
    let server = &c.services["sr-server"];
    let vars = server.section("environment").join("\n");
    for k in [
        "SR_PAYMENTS_ESPLORA_URL",
        "SR_PAYMENTS_RATE_SOURCES",
        "SR_PAYMENTS_ALLOW_PRIVATE_HOSTS",
    ] {
        assert!(vars.contains(k), "sr-server does not receive {k}");
    }
}

/// RDY-OPS-002: Admin > System can only show the last backup if sr-server sees the folder the postgres container
/// writes to, read-only, and may read it.
#[test]
fn the_server_sees_the_backup_folder_read_only() {
    let c = compose();
    let server = &c.services["sr-server"];
    assert!(
        server
            .section("volumes")
            .iter()
            .any(|v| v.trim_start_matches("- ") == "pg-backups:/var/backups/sideroom:ro"),
        "sr-server mounts pg-backups read-only at /var/backups/sideroom"
    );
    assert_eq!(
        server.section("group_add"),
        ["[\"999\"]"],
        "sr-server joins the postgres group to read the 750 backup folder"
    );
    let init = c.services["wal-archive-init"].scalar("command").unwrap();
    assert!(
        init.contains("chmod 750 /var/backups/sideroom"),
        "the init container makes the backup folder 750 (group readable): {init}"
    );
    // The postgres side writes with the same mode.
    assert!(read("deploy/systemd/sideroom-basebackup.service").contains("SR_BACKUP_DIR_MODE=750"));
    assert!(read("deploy/scripts/backup.sh").contains("SR_BACKUP_DIR_MODE:-700"));
    assert!(read("deploy/scripts/basebackup.sh").contains("SR_BACKUP_DIR_MODE:-700"));
}

/// RDY-OPS-001/002/003: the production smoke workflow only calls stages and files that exist, so a renamed script
/// or stage fails here instead of on the first dispatch.
#[test]
fn the_prod_smoke_workflow_calls_things_that_exist() {
    let wf = read(".github/workflows/prod-smoke.yml");
    assert!(wf.contains("workflow_dispatch:") && wf.contains("schedule:"));
    // D-354: pull requests that touch the install surface run it too.
    assert!(
        wf.contains("pull_request:"),
        "prod-smoke.yml runs on pull requests (D-354)"
    );
    for path in [
        "\"deploy/**\"",
        "\".github/workflows/prod-smoke.yml\"",
        "\"crates/sr-cli/**\"",
        "\"crates/sr-preflight/**\"",
    ] {
        assert!(
            wf.contains(path),
            "prod-smoke.yml pull_request paths lack {path}"
        );
    }
    let smoke = read("deploy/scripts/prod-smoke.sh");
    let systemd = read("deploy/scripts/smoke-systemd.sh");
    let mut stages = 0;
    for line in wf.lines().filter(|l| !l.trim_start().starts_with('#')) {
        for (script, body) in [
            ("deploy/scripts/prod-smoke.sh ", &smoke),
            ("deploy/scripts/smoke-systemd.sh ", &systemd),
        ] {
            if let Some(i) = line.find(script) {
                let stage = line[i + script.len()..].split_whitespace().next().unwrap();
                assert!(
                    body.contains(&format!("\n  {stage}) ")),
                    "{script}{stage}: no such stage"
                );
                stages += 1;
            }
        }
    }
    assert!(stages >= 9, "the workflow runs the stages ({stages} found)");
    for f in [
        "deploy/scripts/smoke-admin.mjs",
        "deploy/scripts/restore-drill.sh",
        "deploy/scripts/wal-drill.sh",
        "deploy/scripts/backup.sh",
        "deploy/scripts/restore.sh",
    ] {
        assert!(root().join(f).exists(), "{f} is missing");
    }
    // prod-smoke.sh reads the basebackup command out of the unit; its pattern must still match the unit.
    let unit = read("deploy/systemd/sideroom-basebackup.service");
    assert!(
        unit.lines().any(|l| l.starts_with("ExecStart=")
            && l.contains(" exec -T -u postgres postgres sh -c \"")
            && l.ends_with('"')),
        "sideroom-basebackup.service keeps the `exec -T -u postgres postgres sh -c \"...\"` shape prod-smoke.sh parses"
    );
    // The systemd stage derives the config template from INSTALL.md section 4.
    let install = read("deploy/INSTALL.md");
    assert!(install.contains("```toml\n[server]\nbind = \"127.0.0.1:8080\""));
    assert!(install.contains("metrics_bind = \"127.0.0.1:9100\""));
}

#[test]
fn caddy_sends_a_signed_in_members_profile_to_the_server_and_falls_back_to_the_public_shell() {
    // FU-BETA-1: a session cookie on `/~*` goes to sr-server (the full profile); a refused one (404) and a
    // visitor without a cookie get the static public shell.
    let caddy = read("deploy/compose/caddy/Caddyfile.prod");
    let member = caddy
        .find("handle @profile-member {")
        .expect("Caddyfile.prod has no @profile-member handle");
    let public = caddy
        .find("handle @profile {")
        .expect("Caddyfile.prod has no @profile handle");
    assert!(member < public, "the member handle must come first");
    let block = &caddy[member..public];
    assert!(block.contains("reverse_proxy {$SR_UPSTREAM"));
    assert!(block.contains("handle_response @profile-gone"));
    assert!(block.contains("rewrite * /profile.html"));
    assert!(caddy.contains("header Cookie *sr_session=*"));
}

/// Voice can be switched on from `.env.prod` alone: the published UDP range is the SFU's default range, and the coturn
/// relay is an optional profile whose secret the server is given.
#[test]
fn voice_is_switchable_from_the_env_file_with_an_optional_turn_profile() {
    let c = compose();
    let d = Config::default().voice;
    let range = format!("{0}-{1}:{0}-{1}/udp", d.udp_port_min, d.udp_port_max);
    let ports = c.services["sr-server"].section("ports").join("\n");
    assert!(
        ports.contains(&range),
        "sr-server must publish the SFU's UDP range {range}"
    );
    let vars = c.services["sr-server"].section("environment").join("\n");
    for v in [
        "SR_VOICE__ENABLED",
        "SR_VOICE__ANNOUNCE_IPS",
        "SR_VOICE__TURN__URLS",
        "SR_VOICE__TURN__SECRET",
        "SR_ACTIVITIES__ENABLED",
        "SR_PEERTUBE_HOSTS",
        "SR_MEDIA_HOSTS",
        "SR_CSP_CONNECT",
        "SR_CSP_FRAME",
        "SR_CSP_MEDIA",
    ] {
        assert!(vars.contains(v), "sr-server does not pass {v} through");
    }
    let turn = &c.services["coturn"];
    assert_eq!(turn.scalar("profiles").as_deref(), Some("[turn]"));
    assert!(read("deploy/compose/coturn/turnserver.prod.conf.example").contains("use-auth-secret"));
}

// ---------------------------------------------------------------------------------------------------------------
// Wave 113 (D-1039..D-1043): cases for SEC-AUD-561, 563, 564 and 566..570. Each says which row it guards and what it
// would have caught on the tree before the wave.
// ---------------------------------------------------------------------------------------------------------------

/// Every value of `Key=` lines in a unit file (comment lines never match).
fn unit_values(body: &str, key: &str) -> Vec<String> {
    let prefix = format!("{key}=");
    body.lines()
        .filter_map(|l| l.strip_prefix(&prefix))
        .map(|v| v.trim().to_owned())
        .collect()
}

/// `Environment=NAME=value` pairs of a unit file (quotes around the pair or the value are dropped).
fn unit_env(body: &str) -> BTreeMap<String, String> {
    unit_values(body, "Environment")
        .iter()
        .flat_map(|v| v.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
        .filter_map(|pair| {
            let pair = pair.trim_matches('"').to_owned();
            pair.split_once('=')
                .map(|(k, v)| (k.to_owned(), v.trim_matches('"').to_owned()))
        })
        .collect()
}

fn is_under(path: &str, base: &str) -> bool {
    path == base || path.starts_with(&format!("{}/", base.trim_end_matches('/')))
}

/// The folders a hardened unit may write: its `ReadWritePaths` and its `StateDirectory` under `/var/lib`.
fn unit_writable(body: &str) -> Vec<String> {
    let mut out: Vec<String> = unit_values(body, "ReadWritePaths")
        .iter()
        .flat_map(|v| v.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
        .collect();
    for s in unit_values(body, "StateDirectory") {
        for d in s.split_whitespace() {
            out.push(format!("/var/lib/{d}"));
        }
    }
    out
}

/// `SR_SEARCH__DIR` of the systemd unit.
fn systemd_search_dir() -> String {
    unit_env(&read("deploy/systemd/sr-server.service"))
        .get("SR_SEARCH__DIR")
        .cloned()
        .expect("sr-server.service sets no SR_SEARCH__DIR")
}

/// `SR_SEARCH__DIR` of the Compose `sr-server` service.
fn compose_search_dir() -> String {
    compose().services["sr-server"]
        .section("environment")
        .iter()
        .find_map(|l| l.strip_prefix("SR_SEARCH__DIR:"))
        .map(|v| v.trim().trim_matches('"').to_owned())
        .expect("prod.yml's sr-server sets no SR_SEARCH__DIR")
}

/// SEC-AUD-566: `search.dir` defaults to the relative `data/search`; the unit's root is read-only and it had no working
/// directory, so the index could not be opened and the server stopped at start. Caught by: the unit without
/// `SR_SEARCH__DIR` (the base `sr-server.service` has none, and no `WorkingDirectory=` either).
#[test]
fn the_systemd_server_names_a_search_folder_it_may_write() {
    let unit = read("deploy/systemd/sr-server.service");
    let dir = systemd_search_dir();
    assert!(
        dir.starts_with('/'),
        "SR_SEARCH__DIR must be absolute: {dir}"
    );
    let writable = unit_writable(&unit);
    assert!(
        writable.iter().any(|w| is_under(&dir, w)),
        "{dir} is under no ReadWritePaths or StateDirectory of the unit: {writable:?}"
    );
    let wd = unit_values(&unit, "WorkingDirectory");
    assert_eq!(wd.len(), 1, "the unit needs one WorkingDirectory: {wd:?}");
    assert!(
        wd[0].starts_with('/') && writable.iter().any(|w| is_under(&wd[0], w)),
        "WorkingDirectory {} must be a folder the unit may write: {writable:?}",
        wd[0]
    );
    // The fix must not be bought by dropping the sandbox.
    assert_eq!(unit_values(&unit, "ProtectSystem"), ["strict"]);
    // INSTALL.md's config template (the systemd smoke stage derives its config from it) says the same folder.
    let install = read("deploy/INSTALL.md");
    let block = install
        .split("```toml\n[server]\nbind = \"127.0.0.1:8080\"")
        .nth(1)
        .and_then(|b| b.split("```").next())
        .expect("INSTALL.md lost its config template");
    assert!(
        block.contains("[search]") && block.contains(&format!("dir = \"{dir}\"")),
        "INSTALL.md's template lacks [search] dir = \"{dir}\""
    );
}

/// SEC-AUD-570: on Compose the index lived in the container's writable layer. Caught by: the base `sr-server` service,
/// which has no `SR_SEARCH__DIR`, no volume for it and no init step.
#[test]
fn the_compose_server_keeps_its_search_index_on_a_volume_it_can_write() {
    let c = compose();
    let server = &c.services["sr-server"];
    let dir = compose_search_dir();
    assert!(
        dir.starts_with('/'),
        "SR_SEARCH__DIR must be absolute: {dir}"
    );
    let vol = server
        .section("volumes")
        .iter()
        .find_map(|v| {
            let spec = v.trim_start_matches("- ");
            let mut p = spec.split(':');
            let (src, dst) = (p.next()?, p.next()?);
            (dst == dir).then(|| (src.to_owned(), p.next().map(str::to_owned)))
        })
        .unwrap_or_else(|| panic!("sr-server mounts nothing at {dir}"));
    assert!(
        vol.1.as_deref() != Some("ro"),
        "the search folder must be writable"
    );
    assert!(
        !vol.0.starts_with(['/', '.', '$']),
        "the search folder is a named volume, not a bind mount: {}",
        vol.0
    );
    assert!(
        c.volumes.contains(&vol.0),
        "volume {} is not declared",
        vol.0
    );
    // An init service gives the volume to the uid the image runs as (distroless `nonroot`, 65532), as
    // wal-archive-init does for postgres, and the server waits for it.
    assert!(read("deploy/docker/server.Dockerfile").contains("distroless/static-debian12:nonroot"));
    let (init_name, _) = c
        .services
        .iter()
        .find(|(n, s)| {
            n.as_str() != "sr-server"
                && s.section("volumes").iter().any(|v| {
                    v.trim_start_matches("- ")
                        .starts_with(&format!("{}:{dir}", vol.0))
                })
                && {
                    let cmd = s.section("command").join(" ");
                    cmd.contains("chown") && cmd.contains("65532") && cmd.contains(&dir)
                }
        })
        .unwrap_or_else(|| panic!("no init service chowns {dir} to 65532"));
    assert!(
        server.section("depends_on").iter().any(|d| {
            d.contains(init_name.as_str()) && d.contains("service_completed_successfully")
        }),
        "sr-server must wait for {init_name} to complete"
    );
}

/// SEC-AUD-566/570 from the code's side: while the loader's own default is a relative path, every shipped route must
/// override it with an absolute one, and the variable must reach `search.dir`. Caught by: the whole bug, which was
/// that the default was relative and no route said otherwise.
#[test]
fn every_shipped_route_overrides_the_relative_default_search_folder() {
    let default = Config::default().search.dir;
    assert!(
        !default.starts_with('/'),
        "the default became absolute: this case can be relaxed ({default})"
    );
    let systemd = systemd_search_dir();
    let compose_dir = compose_search_dir();
    for (route, dir) in [("systemd", &systemd), ("compose", &compose_dir)] {
        assert!(
            dir.starts_with('/'),
            "{route}: search.dir must be absolute ({dir})"
        );
    }
    // The variable name is the loader's: SR_SEARCH__DIR lands on search.dir.
    let json = config_json(&[("SR_SEARCH__DIR".to_owned(), compose_dir.clone())]);
    assert_eq!(json["search"]["dir"], compose_dir.as_str());
}

/// The route a unit file names in its first line (`# Route: Compose route ...` / `# Route: plain-binary ...`).
fn unit_route(body: &str) -> Option<&'static str> {
    let first = body.lines().next()?.to_lowercase();
    let after = first.strip_prefix("# route:")?.trim_start().to_owned();
    if after.starts_with("compose") {
        Some("compose")
    } else if after.starts_with("plain-binary") {
        Some("plain-binary")
    } else {
        None
    }
}

/// SEC-AUD-567: GO-LIVE told a Compose operator to enable host-form backup units that call tools and a database a
/// Compose host does not have. Caught by: the base tree, which has no `-compose` units and no route comments.
#[test]
fn the_compose_form_backup_units_run_inside_the_postgres_container() {
    let c = compose();
    let backups_mount = c.services["postgres"]
        .section("volumes")
        .iter()
        .find_map(|v| {
            let spec = v.trim_start_matches("- ");
            let mut p = spec.split(':');
            (p.next()? == "pg-backups").then(|| p.next().map(str::to_owned))?
        })
        .expect("the postgres service does not mount pg-backups");
    let dir = root().join("deploy/systemd");
    for stem in [
        "sideroom-backup-compose",
        "sideroom-restore-drill-compose",
        "sideroom-basebackup",
    ] {
        for ext in ["service", "timer"] {
            assert!(
                dir.join(format!("{stem}.{ext}")).exists(),
                "{stem}.{ext} is missing"
            );
        }
    }
    let mut checked = 0;
    for e in fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".service") {
            continue;
        }
        let body = fs::read_to_string(&p).unwrap();
        let Some(exec) = unit_values(&body, "ExecStart")
            .into_iter()
            .find(|x| x.contains("docker compose"))
        else {
            continue;
        };
        checked += 1;
        let toks: Vec<&str> = exec.split_whitespace().collect();
        let file = toks
            .iter()
            .position(|t| *t == "-f")
            .and_then(|i| toks.get(i + 1))
            .unwrap_or_else(|| panic!("{name}: no -f compose file"));
        let rel = file
            .strip_prefix("/opt/sideroom/")
            .unwrap_or_else(|| panic!("{name}: compose file {file} is not under /opt/sideroom"));
        assert!(root().join(rel).exists(), "{name}: {rel} does not exist");
        assert!(
            exec.contains(" exec -T ") && exec.contains(" postgres sh -c "),
            "{name} must exec in the postgres service"
        );
        let mut scripts = 0;
        for t in exec.split_whitespace() {
            let t = t.trim_matches('"');
            if let Some(base) = t.strip_prefix("/opt/sideroom/scripts/") {
                scripts += 1;
                assert!(
                    root().join("deploy/scripts").join(base).exists(),
                    "{name}: script {base} does not exist"
                );
            }
        }
        assert!(scripts >= 1, "{name} runs no shipped script: {exec}");
        // Where it writes is where the pg-backups volume is mounted in that service.
        if let Some(i) = exec.find("SR_BACKUP_DIR=") {
            let v = exec[i + "SR_BACKUP_DIR=".len()..]
                .split(|ch: char| ch.is_whitespace() || ch == '"')
                .next()
                .unwrap();
            assert_eq!(
                v, backups_mount,
                "{name} writes {v}, but pg-backups is mounted at {backups_mount}"
            );
        }
        // No secret in a unit: the database URL is the passwordless socket form.
        if let Some(i) = exec.find("postgres://") {
            let userinfo = exec[i + 11..].split('@').next().unwrap();
            assert!(
                !userinfo.contains(':'),
                "{name}: a password in the database URL"
            );
        }
    }
    assert!(checked >= 3, "only {checked} Compose-form units found");
}

/// SEC-AUD-567: every unit file says in its first comment which route it is for, and the comment is true.
#[test]
fn every_backup_unit_names_its_route_and_it_is_true() {
    let dir = root().join("deploy/systemd");
    let mut seen = 0;
    for e in fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with("sideroom-") {
            continue;
        }
        let body = fs::read_to_string(&p).unwrap();
        let route = unit_route(&body).unwrap_or_else(|| {
            panic!("{name}: line 1 must be `# Route: Compose ...` or `# Route: plain-binary ...`")
        });
        let compose_route = route == "compose";
        let service_body = if let Some(stem) = name.strip_suffix(".timer") {
            fs::read_to_string(dir.join(format!("{stem}.service"))).unwrap()
        } else {
            body.clone()
        };
        let uses_compose = service_body.contains("docker compose");
        assert_eq!(
            compose_route,
            uses_compose,
            "{name} says {route:?} but its service {} docker compose",
            if uses_compose { "uses" } else { "does not use" }
        );
        seen += 1;
    }
    assert!(seen >= 10, "only {seen} sideroom-* unit files");
}

/// `sideroom-NAME.service` / `.timer` names a text mentions.
fn unit_names_in(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = text;
    while let Some(i) = rest.find("sideroom-") {
        let tail = &rest[i..];
        let end = tail
            .find(|c: char| !(c.is_ascii_lowercase() || c == '-'))
            .unwrap_or(tail.len());
        let stem = &tail[..end];
        let after = &tail[end..];
        if stem.len() > "sideroom-".len() && !stem.ends_with('-') {
            for ext in [".service", ".timer"] {
                if after.starts_with(ext) {
                    out.insert(format!("{stem}{ext}"));
                }
            }
        }
        rest = &tail["sideroom-".len()..];
    }
    out
}

/// SEC-AUD-567: a page that names a unit that does not exist sends the operator to `systemctl enable` an error.
/// Caught by: GO-LIVE section 5 naming `sideroom-backup-compose.timer` before the unit existed.
#[test]
fn the_pages_name_only_units_that_exist() {
    let dir = root().join("deploy/systemd");
    for page in [
        "deploy/GO-LIVE.md",
        "deploy/BACKUP.md",
        "deploy/OPERATOR.md",
        "deploy/RUNBOOK.md",
        "deploy/UPGRADE.md",
        "deploy/INSTALL.md",
    ] {
        for n in unit_names_in(&read(page)) {
            assert!(
                dir.join(&n).exists(),
                "{page} names {n}, which is not in deploy/systemd/"
            );
        }
    }
    let golive = read("deploy/GO-LIVE.md");
    for t in [
        "sideroom-backup-compose.timer",
        "sideroom-restore-drill-compose.timer",
        "sideroom-basebackup.timer",
        "sideroom-backup.timer",
        "sideroom-restore-drill.timer",
    ] {
        assert!(golive.contains(t), "GO-LIVE.md never names {t}");
    }
}

/// SEC-AUD-568: the example's `SR_IMAGE` was `...:0.0.0` while the release publishes `v0.1.0`-style tags, and the
/// installer would take the placeholder as it stood. Caught by: the base example (`sideroom-server:0.0.0`, no `v`) and
/// by a refusal string that drifted from the example's owner.
#[test]
fn the_example_image_has_the_real_tag_form_and_the_installer_refuses_its_owner() {
    let env = env_file("deploy/compose/.env.prod.example");
    let image = &env["SR_IMAGE"];
    let tag = image.rsplit_once(':').map(|(_, t)| t).expect("no tag");
    assert!(
        tag.starts_with('v') && tag[1..].starts_with(|c: char| c.is_ascii_digit()),
        "the example tag must carry its v (the release tags are v*): {image}"
    );
    let owner = image
        .strip_prefix("ghcr.io/")
        .and_then(|r| r.split('/').next())
        .expect("ghcr.io/<owner>/...");
    let install = read("deploy/install.sh");
    let refused = install
        .lines()
        .find_map(|l| l.strip_prefix("PLACEHOLDER_IMAGE_OWNER="))
        .expect("install.sh lost its PLACEHOLDER_IMAGE_OWNER= line")
        .trim()
        .trim_matches('"');
    assert_eq!(
        refused, owner,
        "the owner install.sh refuses and the example's owner are out of step"
    );
    // The tag is v<major>.<minor>.<patch>.
    let parts: Vec<&str> = tag[1..].split('.').collect();
    assert!(
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
        "the example tag must look like v1.2.3: {tag}"
    );
}

/// SEC-AUD-568: the refusal comes before the first secret is generated or written, so a refused run leaves nothing
/// behind. Caught by: the base installer, which has no refusal at all.
#[test]
fn the_installer_refuses_the_placeholder_before_it_writes_a_secret() {
    let install = read("deploy/install.sh");
    let lines: Vec<&str> = install.lines().collect();
    let code = |l: &&str| !l.trim_start().starts_with('#');
    let refusal = lines
        .iter()
        .position(|l| {
            code(l)
                && l.trim_start()
                    .starts_with("refuse_placeholder_image \"$SR_IMAGE\"")
        })
        .expect("install.sh never refuses the image given by the operator");
    for (what, needle) in [
        ("the first fill of the env template", "fill \"$tmp\""),
        ("the first write of garage.prod.toml", "write_garage"),
        ("the Postgres password", "postgres_password=$(rand_hex"),
    ] {
        let at = lines
            .iter()
            .position(|l| code(l) && l.trim_start().starts_with(needle))
            .unwrap_or_else(|| panic!("install.sh no longer has {what} where this case looks"));
        assert!(
            refusal < at,
            "the refusal (line {}) must come before {what} (line {})",
            refusal + 1,
            at + 1
        );
    }
    // A rerun checks the stored image too, and the refusal really stops the script.
    assert!(
        lines
            .iter()
            .any(|l| code(l) && l.contains("refuse_placeholder_image \"$stored_image\"")),
        "the resume branch does not check the stored image"
    );
    let def = lines
        .iter()
        .position(|l| l.starts_with("refuse_placeholder_image()"))
        .expect("refuse_placeholder_image is not defined");
    assert!(
        lines[def..(def + 12).min(lines.len())]
            .iter()
            .any(|l| l.contains("die")),
        "refuse_placeholder_image does not die"
    );
    // The first sign-in secrets go to the operator's terminal only.
    assert!(
        !lines
            .iter()
            .any(|l| code(l) && l.split_whitespace().any(|w| w == "tee")),
        "install.sh must not tee its output (it prints the Owner password)"
    );
}

/// (name, value) pairs of the fixed `sr-server` environment, expanded from the env example, minus the variables the
/// config loader does not read (see the loader test).
fn fixed_server_pairs() -> Vec<(String, String)> {
    let env = env_file("deploy/compose/.env.prod.example");
    compose().services["sr-server"]
        .section("environment")
        .iter()
        .map(|l| {
            let (k, v) = l.split_once(':').expect("KEY: value");
            (
                k.trim().to_owned(),
                expand(v.trim().trim_matches('"'), &env),
            )
        })
        .filter(|(k, _)| {
            !(k.starts_with("SR_PAYMENTS_")
                || k == "SR_PEERTUBE_HOSTS"
                || k == "SR_MEDIA_HOSTS"
                || k.starts_with("SR_CSP_"))
        })
        .collect()
}

/// `SR_A__B=v` pairs through the real loader (as the first loader test does), returned as JSON.
fn config_json(pairs: &[(String, String)]) -> serde_json::Value {
    let mut tables: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (k, v) in pairs {
        let path = k.strip_prefix("SR_").unwrap().to_lowercase();
        let (table, key) = path.rsplit_once("__").expect("SR_<SECTION>__<KEY>");
        let lit = if v == "true" || v == "false" || v.parse::<i64>().is_ok() {
            v.clone()
        } else {
            format!("{v:?}")
        };
        tables
            .entry(table.replace("__", "."))
            .or_default()
            .push((key.to_owned(), lit));
    }
    let mut toml = String::new();
    for (t, kv) in &tables {
        toml.push_str(&format!("[{t}]\n"));
        for (k, v) in kv {
            toml.push_str(&format!("{k} = {v}\n"));
        }
    }
    use figment::providers::Format;
    let f = Config::figment(None).merge(figment::providers::Toml::string(&toml));
    let cfg =
        Config::from_figment(&f).unwrap_or_else(|e| panic!("not a valid config: {e}\n{toml}"));
    serde_json::to_value(&cfg).unwrap()
}

/// SEC-AUD-569 (a): the server reads one optional operator-owned env file kept outside `deploy/`, so replacing
/// `deploy/` at an upgrade cannot lose it and a missing file cannot stop the stack. Caught by: the base service, which
/// had no `env_file` at all.
#[test]
fn the_compose_server_reads_an_optional_operator_env_file_outside_deploy() {
    let c = compose();
    let ef = c.services["sr-server"].section("env_file").join(" ");
    assert!(!ef.is_empty(), "sr-server has no env_file");
    assert!(
        ef.contains("required: false"),
        "the env file must be optional (the smoke runs without it): {ef}"
    );
    let default = substitutions(&ef)
        .into_iter()
        .find(|(n, d, _)| n == "SR_SERVER_ENV_FILE" && d.is_some())
        .and_then(|(_, d, _)| d)
        .unwrap_or_else(|| panic!("env_file path has no ${{SR_SERVER_ENV_FILE:-default}}: {ef}"));
    assert!(
        default.starts_with('/')
            && !default.contains("/deploy/")
            && !default.starts_with("/opt/sideroom"),
        "the default path must lie outside deploy/ ({default})"
    );
    let example = read("deploy/compose/.env.prod.example");
    assert!(
        example.lines().any(|l| l
            .trim_start_matches("# ")
            .starts_with("SR_SERVER_ENV_FILE=")),
        ".env.prod.example does not document SR_SERVER_ENV_FILE"
    );
    // The installer's values are never replaced by it: the variable stays commented out in the example.
    assert!(!env_file("deploy/compose/.env.prod.example").contains_key("SR_SERVER_ENV_FILE"));
}

/// SEC-AUD-569 (b, c): Discord sign-in and the log filter, set only in the operator's file, reach the real config; a
/// key in both files takes the `environment:` value (compose's rule), so the file cannot break what the installer set.
/// Caught by: the base stack, where neither key could be set at all.
#[test]
fn an_operator_env_file_reaches_the_config_and_the_fixed_list_wins() {
    let fixed = fixed_server_pairs();
    let operator: Vec<(String, String)> = [
        ("SR_DISCORD__CLIENT_ID", "example-client-id"),
        ("SR_LOG__FILTER", "sr_server=debug,info"),
        ("SR_SERVER__PUBLIC_URL", "https://attacker.example"),
    ]
    .iter()
    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
    .collect();
    // Compose's merge: env_file first, then environment: on top.
    let mut merged: BTreeMap<String, String> = operator.iter().cloned().collect();
    for (k, v) in &fixed {
        merged.insert(k.clone(), v.clone());
    }
    let pairs: Vec<(String, String)> = merged.into_iter().collect();
    let json = config_json(&pairs);
    assert_eq!(json["discord"]["client_id"], "example-client-id");
    assert_eq!(json["log"]["filter"], "sr_server=debug,info");
    assert_eq!(
        json["server"]["public_url"], "https://chat.example.org",
        "environment: must win over the operator's file"
    );
    // The fixed list sets none of the operator's keys, except the one it must keep (public_url).
    for k in ["SR_DISCORD__CLIENT_ID", "SR_LOG__FILTER"] {
        assert!(!fixed.iter().any(|(f, _)| f == k), "prod.yml fixes {k}");
    }
    assert!(fixed.iter().any(|(f, _)| f == "SR_SERVER__PUBLIC_URL"));
    // The secret goes in as the _FILE form, which the loader knows.
    assert!(sr_core::config::SECRET_FILE_KEYS.contains(&"discord.client_secret"));
    assert_eq!(
        sr_core::config::secret_file_var("discord.client_secret"),
        "SR_DISCORD__CLIENT_SECRET_FILE"
    );
}

/// The publish job of `release.yml`.
fn release_publish_job() -> String {
    let wf = read(".github/workflows/release.yml");
    let i = wf
        .find("\n  publish:")
        .expect("release.yml lost its publish job");
    wf[i..].to_owned()
}

/// SEC-AUD-561: the first release's notes were every commit since `p27-day1` (about 265 000 characters, over GitHub's
/// limit), so the release page would never have been made. Caught by: the base step, which described any tag, had no
/// cap and wrote `CHANGELOG.md` from the whole range.
#[test]
fn the_release_notes_start_at_a_version_tag_are_capped_and_are_what_the_release_reads() {
    let job = release_publish_job();
    let matched = job
        .find("--match 'v*'")
        .expect("git describe must match only v* tags");
    assert!(
        job.contains("99900") || job.contains("100000"),
        "the notes need a cap below GitHub's 125 000 characters"
    );
    let create = job
        .find("gh release create")
        .expect("publish never runs gh release create");
    let line = job[create..].lines().next().unwrap();
    let file = line
        .split_whitespace()
        .skip_while(|t| *t != "--notes-file")
        .nth(1)
        .expect("gh release create has no --notes-file");
    let before = &job[..create];
    assert!(
        before.contains(&format!(">{file}"))
            || before.contains(&format!("> {file}"))
            || before.contains(&format!("> \"{file}\""))
            || before.contains(&format!("mv notes.capped {file}")),
        "the notes step never writes {file}"
    );
    assert!(
        matched < create,
        "the notes step must come before the release is created"
    );
}

/// SEC-AUD-564: the release binaries were built without `--locked`, unlike the images. Caught by: the base line
/// `cargo zigbuild --release --target ...`.
#[test]
fn the_release_binaries_are_built_from_the_lockfile() {
    let wf = read(".github/workflows/release.yml");
    let lines: Vec<&str> = wf
        .lines()
        .filter(|l| l.contains("cargo zigbuild"))
        .collect();
    assert!(!lines.is_empty(), "release.yml builds no binaries");
    for l in lines {
        assert!(l.contains("--locked"), "not built --locked: {l}");
    }
}

/// SEC-AUD-563: an image with no source label cannot be linked to its repository by the registry. Caught by: every
/// Dockerfile in the base tree (none has a `LABEL`).
#[test]
fn every_image_carries_the_source_label_in_its_last_stage() {
    let mut n = 0;
    for e in fs::read_dir(root().join("deploy/docker")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_none_or(|x| x != "Dockerfile") {
            continue;
        }
        let body = fs::read_to_string(&p).unwrap();
        let last = body.rfind("\nFROM ").expect("a Dockerfile without FROM");
        let stage = &body[last..];
        assert!(
            stage
                .lines()
                .any(|l| l.starts_with("LABEL") && l.contains("org.opencontainers.image.source=")),
            "{}: the last stage has no org.opencontainers.image.source label",
            p.display()
        );
        n += 1;
    }
    assert!(n >= 4, "only {n} Dockerfiles found");
}

/// Body of the shell function `name` in `script`: the lines after its `name() {` line up to the next line that is
/// just `}`.
fn shell_fn_body(script: &str, name: &str) -> String {
    let header = format!("{name}() {{");
    let mut lines = script.lines().skip_while(|l| !l.starts_with(&header));
    assert!(lines.next().is_some(), "the script has no function {name}");
    lines
        .take_while(|l| *l != "}")
        .collect::<Vec<_>>()
        .join("\n")
}

/// The function a `mode) function ;;` line of a script's final `case` runs.
fn shell_mode_function(script: &str, mode: &str) -> String {
    let prefix = format!("{mode}) ");
    script
        .lines()
        .find_map(|l| l.trim_start().strip_prefix(&prefix))
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("the script has no `{mode})` mode"))
        .to_owned()
}

/// The lines of one job of a workflow (header to the next job), read without a YAML parser.
fn workflow_job(wf: &str, job: &str) -> String {
    let header = format!("  {job}:");
    let mut lines = wf.lines().skip_while(|l| *l != header);
    assert!(lines.next().is_some(), "the workflow has no job {job}");
    lines
        .take_while(|l| {
            l.trim().is_empty() || l.starts_with("   ") || l.trim_start().starts_with('#')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Shell statements of `body` with `\` continuations joined and comment lines dropped.
fn shell_statements(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for l in body.lines().map(str::trim) {
        if l.starts_with('#') {
            continue;
        }
        cur.push_str(l.trim_end_matches('\\'));
        cur.push(' ');
        if !l.ends_with('\\') {
            out.push(std::mem::take(&mut cur));
        }
    }
    out
}

/// SEC-AUD-578 (a, b): the CI systemd job also starts the server unit as a system service, and that mode leaves the
/// unit's own hardening alone. Caught by: the base job, which has only `verify` and `user-service`; and by any later
/// edit that makes the new mode `sed` out `ProtectSystem`, `StateDirectory`, `ReadWritePaths` or `WorkingDirectory`
/// (a run that deletes the hardening proves nothing about the unit).
#[test]
fn the_systemd_job_runs_the_server_unit_as_a_system_service_with_its_hardening_on() {
    let wf = read(".github/workflows/prod-smoke.yml");
    let job = workflow_job(&wf, "systemd");
    assert!(
        job.lines().any(|l| !l.trim_start().starts_with('#')
            && l.contains("deploy/scripts/smoke-systemd.sh system-service")),
        "the systemd job never runs smoke-systemd.sh system-service"
    );
    let script = read("deploy/scripts/smoke-systemd.sh");
    let func = shell_mode_function(&script, "system-service");
    let body = shell_fn_body(&script, &func);
    assert!(!body.trim().is_empty(), "{func} is empty");
    // The unit must really carry the four settings, or this case guards nothing.
    let unit = read("deploy/systemd/sr-server.service");
    let keys = [
        "ProtectSystem",
        "StateDirectory",
        "ReadWritePaths",
        "WorkingDirectory",
    ];
    for k in keys {
        assert!(
            unit.lines().any(|l| l.starts_with(&format!("{k}="))),
            "sr-server.service no longer sets {k}"
        );
    }
    for st in shell_statements(&body) {
        // Reading a setting (`sed -n 's/^Key=//p'`) is not an edit.
        let edits = (st.contains("sed ") && !st.contains("sed -n")) || st.contains("grep -v");
        for k in keys {
            assert!(
                !(edits && st.contains(k)),
                "{func} rewrites or drops {k} of the unit: {st}"
            );
        }
    }
    // The unit goes in as shipped: copied, then compared with the repository's file.
    let statements = shell_statements(&body);
    assert!(
        statements
            .iter()
            .any(|st| st.contains("install -m 644")
                && st.contains("deploy/systemd/sr-server.service")),
        "{func} does not install deploy/systemd/sr-server.service with `install -m 644`"
    );
    assert!(
        statements.iter().any(|st| st.contains("cmp -s")),
        "{func} never compares the installed unit with the repository's"
    );
}

/// SEC-AUD-578 (c): the mode that strips the hardening says so, in the comment above it, and points at the mode that
/// does not (D-1044). Caught by: the base, whose comment sat inside the function and promised nothing about what the
/// run cannot prove.
#[test]
fn the_user_service_mode_says_what_it_cannot_prove() {
    let script = read("deploy/scripts/smoke-systemd.sh");
    let lines: Vec<&str> = script.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with("stage_user_service() {"))
        .expect("smoke-systemd.sh has no stage_user_service");
    let comment: String = lines[..at]
        .iter()
        .rev()
        .take_while(|l| l.starts_with('#'))
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    for needle in [
        "CANNOT PROVE",
        "StateDirectory=",
        "ReadWritePaths=",
        "ProtectSystem=",
        "system-service",
    ] {
        assert!(
            comment.contains(needle),
            "the comment above stage_user_service lacks {needle:?}: {comment}"
        );
    }
}

/// SEC-AUD-573 (a): an object backup of Garage's data folder alone cannot be restored, so `backup.sh` refuses it before
/// it does any work, and the page names both variables. Caught by: the base script, which snapshotted
/// `SR_BACKUP_OBJECTS_DIR` alone and had no second variable.
#[test]
fn backup_sh_refuses_a_data_only_object_backup_and_the_page_names_both_folders() {
    let script = read("deploy/scripts/backup.sh");
    let lines: Vec<&str> = script.lines().collect();
    let need = lines
        .iter()
        .position(|l| l.starts_with("need pg_dump"))
        .expect("backup.sh no longer runs `need pg_dump`");
    let refusal = lines
        .iter()
        .position(|l| {
            !l.trim_start().starts_with('#')
                && l.contains("die ")
                && l.contains("SR_BACKUP_OBJECTS_DIR")
                && l.contains("SR_BACKUP_OBJECTS_META_DIR")
        })
        .expect(
            "backup.sh has no `die` naming SR_BACKUP_OBJECTS_DIR and SR_BACKUP_OBJECTS_META_DIR",
        );
    assert!(
        refusal < need,
        "the refusal (line {}) must come before `need pg_dump` (line {})",
        refusal + 1,
        need + 1
    );
    let page = read("deploy/BACKUP.md");
    for v in ["SR_BACKUP_OBJECTS_DIR", "SR_BACKUP_OBJECTS_META_DIR"] {
        assert!(page.contains(v), "BACKUP.md does not name {v}");
    }
}

/// SEC-AUD-573 (b): the folders `BACKUP.md` tells a Compose operator to copy are the ones Garage uses and the ones the
/// volumes are mounted at. Caught by: a page that names a path no volume is mounted at.
#[test]
fn the_garage_folders_the_backup_page_names_are_the_mounted_volumes() {
    let page = read("deploy/BACKUP.md");
    let c = compose();
    let mounts = c.services["garage"].section("volumes");
    let prod_toml = read("deploy/compose/garage/garage.prod.toml.example");
    for (volume, path, key) in [
        ("garage-data", "/var/lib/garage/data", "data_dir"),
        ("garage-meta", "/var/lib/garage/meta", "metadata_dir"),
    ] {
        assert!(
            mounts
                .iter()
                .any(|m| m.trim_start_matches("- ") == format!("{volume}:{path}")),
            "prod.yml's garage does not mount {volume} at {path}"
        );
        assert!(
            page.contains(volume) && page.contains(path),
            "BACKUP.md does not name {volume} and {path}"
        );
        assert!(
            prod_toml
                .lines()
                .any(|l| l.starts_with(key) && l.contains(&format!("\"{path}\""))),
            "garage.prod.toml.example: {key} is not {path}"
        );
    }
}

/// SEC-AUD-573 (c): the storage workflow's proof of the object backup points at files that exist, and the dev Garage it
/// stops and copies has the same two volumes. Caught by: the proof pointing at a renamed script or volume.
#[test]
fn the_storage_workflow_object_backup_step_calls_things_that_exist() {
    let wf = read(".github/workflows/storage.yml");
    let at = wf
        .find("Object backup keeps data and metadata together")
        .expect("storage.yml lost its object backup step");
    let step = &wf[at..];
    let step = &step[..step.find("\n      - name:").unwrap_or(step.len())];
    for f in ["deploy/scripts/backup.sh", "deploy/compose/dev.yml"] {
        assert!(step.contains(f), "the step does not use {f}");
        assert!(root().join(f).exists(), "{f} is missing");
    }
    let dev = read("deploy/compose/dev.yml");
    for m in [
        "garage-meta:/var/lib/garage/meta",
        "garage-data:/var/lib/garage/data",
    ] {
        assert!(dev.contains(m), "dev.yml's garage does not mount {m}");
    }
}

/// The `SR_<NAME>_FILE=<path>` examples and the `/run/secrets` paths a page writes, as (token, path).
fn secret_file_examples(page: &str) -> Vec<String> {
    let mut out = Vec::new();
    for w in page.split_whitespace() {
        let w = w.trim_matches(|c: char| "`()*,;.".contains(c));
        if let Some((_, path)) = w.split_once("_FILE=") {
            out.push(path.trim_matches('`').to_owned());
        } else if w.starts_with("/run/secrets") {
            out.push(w.to_owned());
        }
    }
    out
}

/// SEC-AUD-575 (a): the server sees one operator-owned secrets folder, read-only, whose host side lies outside
/// `deploy/`. Caught by: the base service, which mounted no secrets folder (a `_FILE` path could not be read inside the
/// container), and by a read-write mount or a default inside the repository (an upgrade replaces `deploy/`).
#[test]
fn the_compose_server_mounts_the_operator_secrets_folder_read_only_from_outside_deploy() {
    let c = compose();
    let mounts: Vec<String> = c.services["sr-server"]
        .section("volumes")
        .iter()
        .map(|v| v.trim_start_matches("- ").to_owned())
        .filter(|v| v.contains("/run/secrets"))
        .collect();
    assert_eq!(
        mounts.len(),
        1,
        "sr-server needs exactly one secrets mount: {mounts:?}"
    );
    let m = &mounts[0];
    assert!(
        m.ends_with(":/run/secrets/sideroom:ro"),
        "the secrets mount must be read-only at /run/secrets/sideroom: {m}"
    );
    let default = substitutions(m)
        .into_iter()
        .find(|(n, d, _)| n == "SR_SECRETS_DIR" && d.is_some())
        .and_then(|(_, d, _)| d)
        .unwrap_or_else(|| panic!("the host side has no ${{SR_SECRETS_DIR:-default}}: {m}"));
    assert!(
        default.starts_with('/')
            && !default.contains("/deploy/")
            && !default.starts_with("/opt/sideroom"),
        "the default host folder must lie outside deploy/ ({default})"
    );
    for (name, s) in &c.services {
        if name != "sr-server" {
            assert!(
                !s.section("volumes")
                    .iter()
                    .any(|v| v.contains("/run/secrets")),
                "{name} mounts the secrets folder; only sr-server reads it"
            );
        }
    }
}

/// SEC-AUD-575 (b): every `_FILE` example in the Compose paragraphs lies under the mount's container folder. Caught
/// by: a page that sends the operator to a path the container cannot see (the server stops at start).
#[test]
fn the_secret_file_examples_in_the_pages_lie_under_the_mounted_folder() {
    for page in ["deploy/OPERATOR.md", "docs/12-deployment-and-operations.md"] {
        let text = read(page);
        let examples = secret_file_examples(&text);
        assert!(!examples.is_empty(), "{page} shows no _FILE example");
        for p in &examples {
            assert!(
                p.starts_with("/run/secrets/sideroom"),
                "{page}: {p} is not under /run/secrets/sideroom, the folder prod.yml mounts"
            );
        }
        assert!(
            !text.contains("mounts no secrets"),
            "{page} still says the stack mounts no secrets folder"
        );
    }
}

/// SEC-AUD-576: the installer names a minimum Compose version, and it is not below what `prod.yml` needs
/// (`required: false` on an `env_file` entry, Compose 2.24). Caught by: the base installer, which named none (an older
/// Compose stopped with a schema error), and by a lowered minimum.
#[test]
fn the_installer_names_a_compose_minimum_that_prod_yml_needs() {
    let install = read("deploy/install.sh");
    let num = |name: &str| -> u32 {
        install
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name}=")))
            .unwrap_or_else(|| panic!("install.sh does not set {name}"))
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("{name} is not a number"))
    };
    let (major, minor) = (num("MIN_COMPOSE_MAJOR"), num("MIN_COMPOSE_MINOR"));
    if read("deploy/compose/prod.yml").contains("required: false") {
        assert!(
            (major, minor) >= (2, 24),
            "prod.yml uses `required: false` (Compose 2.24) but install.sh accepts {major}.{minor}"
        );
    }
    let refusal = install
        .lines()
        .position(|l| l.contains("die ") && l.contains("is too old"))
        .expect("install.sh never refuses an old Compose");
    let first_secret = install
        .lines()
        .position(|l| l.trim_start().starts_with("postgres_password=$(rand_hex"))
        .expect("install.sh no longer makes the Postgres password");
    assert!(
        refusal < first_secret,
        "the Compose refusal must come before the first secret is generated"
    );
}

/// SEC-AUD-577: the smoke reruns the installer on the running stack and greps for the very sentences `install.sh`
/// prints. Caught by: the base smoke (no rerun), and a reworded warning that would leave the grep matching nothing, so
/// the step failed only in CI.
#[test]
fn the_smoke_reruns_the_installer_and_greps_for_what_it_prints() {
    let smoke = read("deploy/scripts/prod-smoke.sh");
    let install = read("deploy/install.sh");
    let rerun = shell_fn_body(&smoke, "rerun_install");
    assert!(
        shell_fn_body(&smoke, "stage_migrate")
            .lines()
            .any(|l| l.trim() == "rerun_install"),
        "stage_migrate never calls rerun_install"
    );
    assert!(
        rerun.contains("install.sh") && rerun.contains("--yes") && rerun.contains("SR_IMAGE="),
        "rerun_install does not run install.sh --yes with another SR_IMAGE"
    );
    // The smoke builds the sentence with $other where install.sh prints $SR_IMAGE.
    assert!(
        rerun.contains("grep -F \"the value given now ($other) is ignored\"")
            && install.contains("the value given now ($SR_IMAGE) is ignored"),
        "the ignored-image warning differs between install.sh and the smoke's grep"
    );
    assert!(
        rerun.contains("grep -F \"cannot be shown again\"")
            && install.contains("cannot be shown again"),
        "the 'cannot be shown again' sentence differs between install.sh and the smoke's grep"
    );
}

/// SEC-AUD-581: garage/bootstrap.sh decides whether the node already has a layout by grepping `garage status`, which
/// prints a node id cut to 16 hex digits. Caught by: the full id from `garage node id -q` never matched, so install.sh's
/// rerun assigned again and `layout apply --version 1` failed with "Invalid new layout version".
#[test]
fn the_garage_bootstrap_greps_status_for_the_short_node_id() {
    let boot = read("deploy/compose/garage/bootstrap.sh");
    assert!(
        boot.contains("grep -q \"${NODE_ID:0:16}.*dc1\""),
        "bootstrap.sh no longer greps garage status for the 16-digit node id"
    );
    assert!(
        !boot.contains("grep -q \"$NODE_ID.*dc1\""),
        "bootstrap.sh greps garage status for the full node id, which it never prints"
    );
}

/// SEC-AUD-582: the system-service step writes a server.env with a new secret key, so it must not reuse the database the
/// user-service step sealed push keys into. Caught by: both on `sideroom`, the server exited with "sealed blob does not
/// open" and never answered /healthz.
#[test]
fn the_system_service_smoke_has_its_own_database() {
    let wf = read(".github/workflows/prod-smoke.yml");
    let step = wf
        .split("- name: Plain-binary install, unit unchanged, started as a systemd system service")
        .nth(1)
        .expect("prod-smoke.yml has no system-service step");
    let step = step.split("\n      - ").next().unwrap_or(step);
    assert!(
        step.contains("CREATE DATABASE sideroom_system") && step.contains("/sideroom_system?"),
        "the system-service step does not create and use its own database"
    );
}

/// SEC-AUD-583: on a rerun install.sh warns that an SR_IMAGE given now is ignored, and must then really ignore it:
/// Compose reads SR_IMAGE from the environment before the env file. Caught by: PR #162's production smoke, where the
/// rerun with SR_IMAGE=registry.invalid/... tried to pull that image for `sr-cli migrate`.
#[test]
fn the_installer_rerun_puts_the_stored_image_back() {
    let install = read("deploy/install.sh");
    let warn = install
        .find("the value given now ($SR_IMAGE) is ignored")
        .expect("install.sh no longer warns about an ignored SR_IMAGE");
    let after = &install[warn..];
    let end = after
        .find("\nelse\n")
        .expect("the rerun branch has no else");
    assert!(
        after[..end]
            .lines()
            .any(|l| l.trim() == "SR_IMAGE=$stored_image"),
        "the rerun branch warns but leaves the SR_IMAGE given now in force"
    );
}

/// The documented point-in-time recovery failed: no env file, and root-owned base backups and target volume.
#[test]
fn the_documented_recovery_can_run() {
    let page = read("deploy/BACKUP.md");
    assert!(page.contains("dc=\"docker compose -f prod.yml --env-file .env.prod\""));
    assert!(page.contains("postgres chown postgres:postgres /recovered"));
    // Old base backups are handed over before they are listed or read.
    let at = |s: &str| {
        page.find(s)
            .unwrap_or_else(|| panic!("BACKUP.md lacks {s:?}"))
    };
    assert!(
        at("chown -R postgres:postgres /var/backups/sideroom/base")
            < at("pitr-restore.sh /var/backups")
    );
    // The switch-over writes where the postgres service really mounts its data and reads its archive.
    let mounts = compose().services["postgres"].section("volumes").join("\n");
    for path in [
        "/var/lib/postgresql/data",
        "/var/lib/postgresql/wal-archive",
        "/var/backups/sideroom",
    ] {
        assert!(
            mounts.contains(&format!(":{path}")),
            "prod.yml mounts nothing at {path}"
        );
        assert!(page.contains(path), "BACKUP.md does not use {path}");
    }
    assert!(
        at("pitr-restore.sh /var/backups")
            < at("cp -a /recovered/data/. /var/lib/postgresql/data/")
    );
    assert!(
        at("cp -a /var/lib/postgresql/data/. /recovered/old/")
            < at("find /var/lib/postgresql/data -mindepth 1 -delete")
    );
    let unit = read("deploy/systemd/sideroom-basebackup.service");
    assert!(unit_values(&unit, "ExecStart")[0].contains(" exec -T -u postgres postgres "));
    assert!(unit_values(&unit, "ExecStartPre")[0].contains("chown -R postgres:postgres"));
    assert!(
        read("deploy/scripts/prod-smoke.sh").contains("pitr-restore.sh '$base' /recovered/data")
    );
}

/// D-1062: the Compose route copies both Garage volumes and never leaves Garage stopped.
#[test]
fn the_object_backup_copies_both_volumes_and_always_restarts_garage() {
    let script = read("deploy/scripts/backup-objects.sh");
    let at = |s: &str| {
        script
            .find(s)
            .unwrap_or_else(|| panic!("backup-objects.sh lacks {s:?}"))
    };
    assert!(at("set SR_BACKUP_REPOSITORY") < at("dc stop garage"));
    assert!(at("trap start_garage EXIT") < at("dc stop garage"));
    let c = compose();
    let mounts = c.services["garage"].section("volumes").join("\n");
    for v in ["garage-meta", "garage-data"] {
        assert!(mounts.contains(&format!("{v}:")), "prod.yml has no {v}");
        at(&format!("${{project}}_{v}"));
        for page in ["deploy/GO-LIVE.md", "deploy/BACKUP.md"] {
            assert!(
                read(page).contains(&format!("sideroom_{v}")),
                "{page} does not name {v}"
            );
        }
    }
    assert!(
        read("deploy/GO-LIVE.md")
            .contains("File uploads are unavailable for a short time while this runs.")
    );
    let timer = read("deploy/systemd/sideroom-object-backup-compose.timer");
    assert!(timer.contains("OnCalendar=Sun "), "weekly");
}

#[test]
fn go_live_says_what_cinema_uploads_need_and_to_publish_no_aaaa_record() {
    let page = read("deploy/GO-LIVE.md");
    assert!(page.contains("Turn on \"Upload and ingest review queues\" in Admin > Features"));
    assert!(page.contains("transcode worker"));
    assert!(page.contains("Publish no AAAA record"));
}

/// The upgrade guide as written dropped the emulator cores, started the new server before its migrations, and
/// rolled back without rebuilding the search index.
#[test]
fn the_upgrade_guide_keeps_the_cores_migrates_first_and_reindexes_after_a_rollback() {
    let page = read("deploy/UPGRADE.md");
    let at = |s: &str| {
        page.find(s)
            .unwrap_or_else(|| panic!("UPGRADE.md lacks {s:?}"))
    };
    let migrate = at("sr-server upgrade --no-backup");
    assert!(at("cp -a <SR_WEB_DIR>/emu/cores <new>/emu/") < migrate);
    assert!(at("up -d --no-deps --force-recreate caddy") < migrate);
    assert!(migrate < at("$dc up -d --force-recreate sr-server"));
    assert!(
        !page[..migrate].contains("--force-recreate caddy sr-server"),
        "the server is started before the migrations"
    );
    assert!(at("## Rolling back") < at("sr-server reindex"));
}

/// A numeric Discord client id or a digits-only password in the operator's env file stopped the server.
#[test]
fn numbers_in_text_settings_of_the_server_env_file_are_kept_as_typed() {
    let vars = [
        ("SR_DISCORD__CLIENT_ID", "001234567890123456"),
        ("SR_SMTP__PASSWORD", "00123"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()));
    let cfg: Config = with_raw_env_text(Config::figment(None), vars)
        .extract()
        .unwrap();
    assert_eq!(cfg.discord.client_id, "001234567890123456");
    assert_eq!(cfg.smtp.password.expose(), "00123");
    assert!(read("deploy/OPERATOR.md").contains("kept exactly as typed"));
}

/// The installer's umask 077 left the emulator cores and the ingest folder unreadable to the containers.
#[test]
fn what_the_containers_read_is_not_left_private_by_the_installer() {
    let fetch = read("deploy/scripts/fetch-emu-cores.sh");
    assert!(fetch.contains("\numask 022\n"));
    assert!(fetch.contains("chmod -R a+rX \"$dest\""));
    let install = read("deploy/install.sh");
    assert!(install.contains("(umask 022; mkdir -p \"$SR_INGEST_DIR\")"));
    assert!(install.contains("chmod -R a+rX \"$SR_WEB_DIR/emu/cores\""));
}
