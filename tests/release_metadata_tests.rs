#[test]
fn cargo_toml_declares_publication_metadata() {
    let manifest = std::fs::read_to_string("Cargo.toml").unwrap();
    assert!(manifest.contains("version = \"0.2.0\""));
    assert!(manifest.contains("license = \"MIT\""));
    assert!(manifest.contains("repository = \"https://github.com/LEMNXCIX/llama-r\""));
    assert!(manifest.contains("description ="));
    assert!(std::path::Path::new("LICENSE").exists());
    let changelog = std::fs::read_to_string("CHANGELOG.md").unwrap();
    assert!(changelog.contains("## [0.2.0] - 2026-11-25"));
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
}

/// The MCP server and its three client transports must all report the crate's
/// real version instead of a hardcoded 0.1.0 (5 sites across 4 files).
#[test]
fn mcp_versions_come_from_cargo_package_version() {
    let version = env!("CARGO_PKG_VERSION");
    assert!(
        read("Cargo.toml").contains(&format!("version = \"{version}\"")),
        "Cargo.toml must declare the version this crate is built with"
    );

    for site in [
        "src/api/mcp_api.rs",
        "src/adapters/mcp/http.rs",
        "src/adapters/mcp/streaming.rs",
        "src/adapters/mcp/stdio.rs",
    ] {
        let code = read(site);
        assert!(
            !code.contains("\"0.1.0\""),
            "{site} still hardcodes the stale MCP version"
        );
        assert!(
            code.contains("env!(\"CARGO_PKG_VERSION\")"),
            "{site} must take its version from Cargo.toml"
        );
    }

    let stdio = read("src/adapters/mcp/stdio.rs");
    assert_eq!(
        stdio.matches("env!(\"CARGO_PKG_VERSION\")").count(),
        2,
        "the two stdio clientInfo sites must both use the package version"
    );
}

#[test]
fn docs_do_not_claim_conversation_history_is_public() {
    let agents = read("AGENTS.md");
    for stale in [
        "no admin token on the conversation-history endpoints",
        "they stay public",
    ] {
        assert!(!agents.contains(stale), "AGENTS.md still says: {stale}");
    }
    assert!(
        agents.contains("Conversation-history endpoints are **admin-gated**"),
        "AGENTS.md must say history is behind X-Admin-Token"
    );

    let readme = read("README.md");
    for stale in [
        "auth en los endpoints de historial (siguen públicos",
        "historial de conversaciones siguen públicos",
    ] {
        assert!(!readme.contains(stale), "README.md still says: {stale}");
    }
    assert!(
        readme.contains("/api/conversations*"),
        "README.md must name the admin-gated conversation endpoints"
    );
}

#[test]
fn docs_do_not_promise_an_approval_timeout_by_default() {
    for line in read("README.md").lines() {
        if line.contains("timeout por defecto") && line.contains("120 s") {
            assert!(
                line.contains("APPROVAL_PARK=false"),
                "approval timeout must be conditioned on APPROVAL_PARK=false: {line}"
            );
        }
    }
    assert!(
        read("README.md")
            .to_lowercase()
            .contains("sin deadline salvo `approval_park=false`"),
        "README.md must state the default approval wait has no deadline"
    );
}

#[test]
fn docs_flag_the_llama_cpp_router_port_difference() {
    let mut flagged = 0;
    for line in read("README.md").lines() {
        if line.contains("8080") && (line.contains("llama-server") || line.contains("ROUTER_URL")) {
            assert!(
                line.contains("9931"),
                "router port line must mention 9931: {line}"
            );
            assert!(
                line.contains("listening on"),
                "router port line must tell the operator to check `listening on`: {line}"
            );
            flagged += 1;
        }
    }
    assert!(flagged >= 2, "expected both router port lines in README.md");
}

#[test]
fn d4_spec_cites_the_current_router_url_line_in_agents() {
    let spec = read("docs/superpowers/specs/2026-11-30-cleanup-consistency-d4-design.md");
    let line = spec
        .lines()
        .find(|l| l.contains("Puerto router 8080 en README"))
        .expect("D4 spec must describe the router port item");
    assert!(line.contains("AGENTS.md:59"), "stale citation: {line}");
    assert!(!line.contains("AGENTS.md:57"), "stale citation: {line}");
}

#[test]
fn generated_error_artifact_is_tracked_out() {
    assert!(
        !std::path::Path::new("error.json").exists(),
        "error.json is a generated artifact and must not be in the repo"
    );
}
