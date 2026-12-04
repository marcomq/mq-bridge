//! The agent bus: one spool directory per agent, so agents on one machine can message each other.

use super::*;

/// Appended to the instructions above only when `--agent-bus` is on.
pub(super) const AGENT_BUS_INSTRUCTIONS: &str = " Agents on one machine can also message each other: `agent_send` delivers to a named \
     peer and is always available, while `agent_listen` opens this server's own inbox and \
     is off until called — so nothing reaches this agent unless it opts in. Once \
     listening, collect mail with `route_messages` on route `agent-inbox`. `server_info` \
     reports the bus: who is listening here, and which peers have an inbox.";

/// The tools that exist only when the agent bus is on.
pub(super) const AGENT_TOOLS: [&str; 2] = ["agent_listen", "agent_send"];

/// Route name of this process's agent inbox. Fixed, so `route_messages` can read
/// the mailbox without the caller having to remember a generated name.
pub(super) const AGENT_INBOX_ROUTE: &str = "agent-inbox";

/// How many inbox messages are held for `route_messages` to collect.
pub(super) const AGENT_INBOX_CAPTURE: usize = 200;

/// Root holding one directory per agent on this machine. The directory listing
/// *is* the registry: an inbox exists only because an agent opened one.
pub(crate) fn agents_root() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("MQB_AGENTS_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .ok_or_else(|| anyhow::anyhow!("no HOME or USERPROFILE set; set MQB_AGENTS_DIR instead"))?;
    Ok(PathBuf::from(home).join(".mqb-agents"))
}

/// One agent name is one directory name, so anything that could escape the root
/// or collide with `dir_spool`'s own control files is rejected.
///
/// `:` is refused alongside the separators because every Windows path prefix —
/// a drive, a verbatim `\\?\` and a UNC share alike — is built from one of the
/// three, and `join` treats a prefix as a new root rather than as a name.
pub(crate) fn validate_agent_name(name: &str) -> anyhow::Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        // `?` and `#` too: the name goes into a `spool://`/`file://` URI, where they
        // would start a query or fragment and silently retarget the inbox.
        || trimmed.contains(['/', '\\', ':', '?', '#'])
        || trimmed.starts_with('.')
        || matches!(trimmed, "DONE" | "PRODUCER" | "CONSUMER")
        || is_windows_reserved(trimmed)
    {
        anyhow::bail!("invalid agent name '{name}': use a plain directory-safe name");
    }
    Ok(trimmed)
}

/// Whether the name is a Windows device name, which cannot become a directory
/// there whatever the extension: `con.txt` still opens the console.
pub(super) fn is_windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    if stem.eq_ignore_ascii_case("CON")
        || stem.eq_ignore_ascii_case("PRN")
        || stem.eq_ignore_ascii_case("AUX")
        || stem.eq_ignore_ascii_case("NUL")
    {
        return true;
    }
    let mut chars = stem.chars();
    match (chars.next(), chars.next(), chars.next(), chars.next()) {
        (Some(a), Some(b), Some(c), Some(d)) if chars.next().is_none() => {
            let prefix = [a, b, c].map(|ch| ch.to_ascii_uppercase());
            (prefix == ['C', 'O', 'M'] || prefix == ['L', 'P', 'T']) && ('1'..='9').contains(&d)
        }
        _ => false,
    }
}

pub(super) fn agents_dir() -> Result<PathBuf, McpError> {
    agents_root().map_err(|e| internal(e.to_string()))
}

pub(super) fn agent_dir(name: &str) -> Result<PathBuf, McpError> {
    let trimmed = validate_agent_name(name).map_err(|e| invalid(e.to_string()))?;
    Ok(agents_dir()?.join(trimmed))
}

/// The default local transport: a `dir_spool` queue with no metadata sidecar, so
/// one message is one atomically-renamed file and any process that can write a
/// file can take part.
pub(super) fn agent_spool_endpoint(dir: &Path, sending: bool) -> Result<Endpoint, McpError> {
    let mut spool = serde_json::json!({
        "path": dir.to_string_lossy(),
        "metadata_extension": "",
    });
    if sending {
        // Several agents write one inbox, so names must not collide and the
        // producer lock must not refuse the second sender.
        spool["naming_pattern"] = serde_json::json!("{seq:09}-{message_id}");
        spool["claim"] = serde_json::json!("warn");
    }
    serde_json::from_value(serde_json::json!({ "dir_spool": spool }))
        .map_err(|e| internal(format!("could not build the agent inbox endpoint: {e}")))
}

/// Whether a listener is actually running on `inbox`.
///
/// `dir_spool` holds its `CONSUMER` lock only while a draining consumer is open,
/// but a crashed listener leaves the file behind — so the lock's *owner* is the
/// question, not the file's existence. `get_owner` reports a dead owner as free
/// and clears the lock, exactly as the next `dir_spool` start would.
///
/// That cleanup is the one write behind `server_info`'s `read_only_hint`: it only
/// ever removes a lock whose owner is gone, which no caller can still be relying
/// on, and pidlock offers no liveness read without it.
pub(super) fn consumer_alive(inbox: &Path) -> bool {
    pidlock::Pidlock::new_validated(inbox.join("CONSUMER"))
        .map(|lock| !matches!(lock.get_owner(), Ok(None)))
        .unwrap_or(false)
}

/// Every agent that has an inbox, whether its listener is currently running, and
/// how much unread mail is waiting.
pub(super) fn agent_peers() -> Vec<serde_json::Value> {
    let Ok(root) = agents_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut peers: Vec<serde_json::Value> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let path = e.path();
            let pending = std::fs::read_dir(&path)
                .map(|d| {
                    d.flatten()
                        .filter(|f| f.file_name().to_string_lossy().ends_with(".bin"))
                        .count()
                })
                .unwrap_or(0);
            serde_json::json!({
                "name": e.file_name().to_string_lossy(),
                "pending": pending,
                "listening": consumer_alive(&path),
            })
        })
        .collect();
    peers.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    peers
}
