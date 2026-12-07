use std::{
    fs::{self, OpenOptions, TryLockError},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use toml_edit::{DocumentMut, Item, Key, Table, value};

use crate::{
    atm,
    config::{Config, Route, normalize_number, validate_person_name},
    state,
};

#[derive(Subcommand)]
pub enum Action {
    /// Register a person with ATM and map their WhatsApp number
    Add {
        name: String,
        number: String,
        /// Assistant for this person (default: keep their existing choice)
        #[arg(long)]
        agent: Option<String>,
    },
    /// Switch an existing person's assistant
    Set {
        name: String,
        /// Assistant id, or 'default' to use the bridge's default
        #[arg(long)]
        agent: String,
    },
    /// Remove a person from ATM and unmap their WhatsApp number
    Remove { name: String },
}

pub async fn update(config_path: &Path, action: Action) -> Result<()> {
    let name = match &action {
        Action::Add { name, .. } | Action::Set { name, .. } | Action::Remove { name } => name,
    };
    validate_person_name(name)?;
    // Lock the real config file's sidecar so concurrent updates through a
    // symlink and through its target cannot overwrite one another.
    let path = fs::canonicalize(config_path).context("resolve config for update")?;
    let mut lock_name = path
        .file_name()
        .context("config file has no name")?
        .to_owned();
    lock_name.push(".lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_file_name(lock_name))
        .context("open config lock")?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => bail!("another process is updating this config; retry"),
        Err(TryLockError::Error(error)) => return Err(error).context("lock config"),
    }
    let original = fs::read_to_string(&path).context("read config for update")?;
    let config = Config::parse_at(config_path, &original)?;
    let owner = &config.owner_address[1..] == name;
    let old = config.route_for_person(name);
    let mut document: DocumentMut = original.parse().context("parse config for editing")?;
    match &action {
        Action::Add { number, agent, .. } => {
            ensure!(!owner, "cannot manage the owner as a guest");
            let mut number = number.clone();
            normalize_number("WhatsApp number", &mut number)?;
            if old.as_ref().map(|route| &route.number) != Some(&number) {
                ensure!(
                    !config.people.contains_key(&number),
                    "number is already mapped to another person; remove that person first"
                );
                edit_mapping(&mut document, name, Some(&number))?;
            }
            if let Some(agent) = agent {
                edit_agent(&mut document, name, agent)?;
            }
        }
        Action::Set { agent, .. } => {
            ensure!(old.is_some(), "no WhatsApp person '{name}' to update");
            edit_agent(&mut document, name, agent)?;
        }
        Action::Remove { .. } => {
            ensure!(!owner, "cannot manage the owner as a guest");
            if old.is_some() {
                edit_mapping(&mut document, name, None)?;
                edit_agent(&mut document, name, "default")?;
            }
        }
    }
    let updated = document.to_string();
    let next = Config::parse_at(config_path, &updated)?;
    let new = next.route_for_person(name);
    match (&action, &new) {
        (Action::Remove { .. }, _) => atm::remove_person(&config.atm, name).await?,
        (_, Some(route)) if route.guest => atm::add_person(&config.atm, name, &route.agent).await?,
        _ => (),
    }
    if updated == original {
        return Ok(());
    }

    let changed = old != new;
    let saved = publish_route(&config, &path, &original, &updated, name, new, changed).await;
    if owner {
        saved
    } else {
        saved.context("ATM person updated, but WhatsApp update did not finish; rerun the command")
    }
}

async fn publish_route(
    config: &Config,
    path: &Path,
    original: &str,
    updated: &str,
    name: &str,
    new: Option<Route>,
    changed: bool,
) -> Result<()> {
    // Snapshot before publishing a changed route, so even an immediate reply
    // after the command returns falls after this baseline.
    let baseline = match &new {
        Some(route) if changed => {
            state::create_state_dir(&config.state_dir).context("prepare cursor directory")?;
            Some(
                atm::history_tip(&config.atm, route.conversation())
                    .await
                    .context("could not read the person's history; rerun the command")?,
            )
        }
        _ => None,
    };
    let _routes = state::lock_routes(&config.state_dir).context("lock WhatsApp routes")?;
    ensure!(
        fs::read_to_string(path).context("re-read config")? == original,
        "config changed during update"
    );
    if changed {
        state::clear_cursors(&config.state_dir, name, None)
            .context("clear old WhatsApp reply cursors")?;
    }
    if let Some((route, baseline)) = new.zip(baseline) {
        atm::seed_cursor(&route.cursor_path(&config.state_dir), baseline)
            .context("save new WhatsApp reply cursor")?;
    }
    state::write_atomic(path, updated.as_bytes()).context("save WhatsApp mapping")
}

fn edit_agent(document: &mut DocumentMut, name: &str, agent: &str) -> Result<()> {
    if agent == "default" && !document.contains_key("agents") {
        return Ok(());
    }
    let agents = document
        .as_table_mut()
        .entry("agents")
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .context("agents mapping must be a table")?;
    if agent == "default" {
        agents.remove(name);
    } else if let Some(item) = agents.get_mut(name) {
        if item.as_str() != Some(agent) {
            let mut next = toml_edit::Value::from(agent);
            if let Some(old) = item.as_value() {
                *next.decor_mut() = old.decor().clone();
            }
            *item = Item::Value(next);
        }
    } else {
        agents.insert(name, value(agent));
    }
    Ok(())
}

fn edit_mapping(document: &mut DocumentMut, name: &str, number: Option<&str>) -> Result<()> {
    let people = document
        .as_table_mut()
        .entry("people")
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .context("people mapping must be a table")?;
    // Find the actual TOML key, which can still include spaces and a leading +.
    let old = people
        .iter()
        .find_map(|(key, item)| (item.as_str() == Some(name)).then(|| key.to_owned()));
    let previous = old.and_then(|key| {
        let old_key = people.key(&key).cloned()?;
        let item = people.remove(&key)?;
        Some((old_key, item))
    });
    if let Some(number) = number {
        if let Some((old_key, item)) = previous {
            let key = Key::new(number)
                .with_leaf_decor(old_key.leaf_decor().clone())
                .with_dotted_decor(old_key.dotted_decor().clone());
            people.entry_format(&key).or_insert(item);
        } else {
            people.insert(number, value(name));
        }
    }
    Ok(())
}
