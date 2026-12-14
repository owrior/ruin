//! `ruin init --from-db <url>`: adopt an existing database in one reviewed step.
//!
//! Reads the database (never writes to it, never claims it: the first `ruin apply` does that),
//! writes `ruin.toml` with any password replaced by a `${VAR}`, writes the schema split into
//! files, puts everything ruin leaves unmanaged into `schema/ignore.hcl` with the reason for each,
//! and finally plans the written files against the same database, which must say "No changes".

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use ruin_core::ignore::{Ignore, ObjectKind, Unmanaged, glob};
use ruin_core::{Schema, identity, state};

use super::{Cli, Config, expand_env_vars, plan_options, print_plan, print_warnings, registry};

/// Other migration tools' bookkeeping tables, matched by name ignoring case, with the tool.
pub const MIGRATION_TOOLS: &[(&str, &str)] = &[
    ("alembic_version", "Alembic"),
    ("flyway_schema_history", "Flyway"),
    ("schema_migrations", "Rails, golang-migrate or dbmate"),
    ("ar_internal_metadata", "Rails"),
    ("_sqlx_migrations", "SQLx"),
    ("__diesel_schema_migrations", "Diesel"),
    ("seaql_migrations", "SeaORM"),
    ("knex_migrations", "Knex"),
    ("knex_migrations_lock", "Knex"),
    ("django_migrations", "Django"),
    ("refinery_schema_history", "Refinery"),
    ("goose_db_version", "goose"),
    ("databasechangelog", "Liquibase"),
    ("databasechangeloglock", "Liquibase"),
    ("_prisma_migrations", "Prisma"),
    ("__efmigrationshistory", "Entity Framework"),
];

/// The tool whose bookkeeping table `table` is, if any.
pub fn migration_tool(table: &str) -> Option<&'static str> {
    MIGRATION_TOOLS.iter().find(|(name, _)| name.eq_ignore_ascii_case(table)).map(|(_, tool)| *tool)
}

/// How the schema is split into files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    /// One file per table (`schema/<table>.hcl`), plus enums, views and ignore files.
    Table,
    /// Tables sharing a name prefix before the first `_` (`billing_invoices`,
    /// `billing_payments`) in one file named after it; a table sharing its prefix with no other
    /// gets a file of its own.
    Prefix,
    /// Everything in `schema/schema.hcl`.
    None,
}

impl std::str::FromStr for Split {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "table" => Ok(Split::Table),
            "prefix" => Ok(Split::Prefix),
            "none" => Ok(Split::None),
            other => Err(format!("unknown split `{other}`: use table (one file per table), prefix or none")),
        }
    }
}

/// `ruin init` options (the environment name comes from the global `-e`).
pub struct InitArgs<'a> {
    pub from_db: &'a str,
    pub dir: &'a Path,
    pub project: Option<&'a str>,
    pub tables: &'a [String],
    pub exclude: &'a [String],
    pub split: Split,
    pub force: bool,
    /// `--allow-untrusted-roles`: warn instead of refusing (see docs/design/security.md).
    pub allow_untrusted_roles: bool,
    /// `--trust-role`: roles trusted by name.
    pub trusted_roles: Vec<String>,
}

/// What [`adopt`] decided: the schema to write (adopted objects, the ignore rules and why).
pub struct Adoption {
    pub schema: Schema,
    /// Migration tools' tables found, with the tool.
    pub tools: Vec<(String, &'static str)>,
    /// Tables left out by `--table`/`--exclude`.
    pub unadopted: Vec<String>,
    /// `--table` patterns that matched no table (probably a typo).
    pub unmatched: Vec<String>,
}

/// Splits a dumped schema (see [`state::dump_state`]) into what is adopted and what is ignored:
/// tables not selected by `tables`/`exclude` globs and other migration tools' tables go into the
/// ignore rules with a reason, as do views reading anything not adopted (a new environment could
/// not create them). Enums stay: an unadopted table may still use them, and ruin cannot ignore
/// one.
pub fn adopt(mut schema: Schema, tables: &[String], exclude: &[String]) -> Adoption {
    let selected = |name: &str| {
        (tables.is_empty() || tables.iter().any(|p| glob(p, name))) && !exclude.iter().any(|p| glob(p, name))
    };
    let mut reasons: BTreeMap<(ObjectKind, String), String> = BTreeMap::new();
    let mut tools = Vec::new();
    let mut unadopted = Vec::new();
    for name in schema.tables.keys() {
        // Named exactly with --table, a migration tool's table is adopted like any other.
        let named = tables.iter().any(|p| p == name);
        if let Some(tool) = migration_tool(name).filter(|_| !named) {
            tools.push((name.clone(), tool));
            reasons.insert(
                (ObjectKind::Table, name.clone()),
                format!("is the migration bookkeeping of {tool} (left to that tool)"),
            );
        } else if !selected(name) {
            unadopted.push(name.clone());
            reasons.insert(
                (ObjectKind::Table, name.clone()),
                "is not adopted yet (left out by --table/--exclude)".to_string(),
            );
        }
    }
    let all_tables: Vec<&String> = schema
        .tables
        .keys()
        .chain(schema.unmanaged.iter().filter(|u| u.kind == ObjectKind::Table).map(|u| &u.name))
        .collect();
    let unmatched = tables.iter().filter(|p| !all_tables.iter().any(|t| glob(p, t))).cloned().collect();

    // Views reading what is not adopted (ignored here, or left unmanaged by the dump), to a
    // fixed point since views read views.
    let mut absent: BTreeSet<String> = reasons.keys().map(|(_, n)| n.to_ascii_lowercase()).collect();
    absent
        .extend(schema.unmanaged.iter().filter(|u| !u.kind.is_child()).map(|u| u.name.to_ascii_lowercase()));
    loop {
        let mut more = false;
        for view in schema.views.values() {
            let key = (ObjectKind::View, view.name.clone());
            if reasons.contains_key(&key) {
                continue;
            }
            let reads: BTreeSet<String> = ruin_core::views::referenced_relations(&view.sql)
                .into_iter()
                .chain(view.depends_on.iter().cloned())
                .collect();
            if let Some(gone) = reads.iter().find(|r| absent.contains(&r.to_ascii_lowercase())) {
                reasons.insert(key, format!("reads {gone}, which is not adopted"));
                absent.insert(view.name.to_ascii_lowercase());
                more = true;
            }
        }
        if !more {
            break;
        }
    }

    let mut extra = Ignore::default();
    for (kind, name) in reasons.keys() {
        extra.patterns_mut(*kind).push(name.clone());
    }
    let mut rules = schema.ignore.clone();
    rules.merge(&extra);
    let uncovered = ruin_core::ignore::isolate(&mut schema, &rules);
    debug_assert!(uncovered.is_empty(), "the dump's rules cover every refusal");
    for u in &mut schema.unmanaged {
        if let Some(reason) = reasons.get(&(u.kind, u.name.clone())).filter(|_| u.table.is_none()) {
            u.reason = Some(reason.clone());
        }
    }
    // The refusals left once ignored tables took their children along, then the rest.
    let mut ignore = Ignore::for_refused(&schema.unmanaged);
    ignore.merge(&extra);
    schema.ignore = ignore;
    Adoption { schema, tools, unadopted, unmatched }
}

/// A schema file to write: its name in the schema directory, contents, and what it holds.
pub struct SchemaFile {
    pub name: String,
    pub hcl: String,
    pub holds: String,
}

/// The files `schema` is written as. File names are the table (or prefix) names, made safe:
/// characters other than letters, digits, `_`, `-` and `.` become `_`, and names that would clash
/// (ignoring case, as macOS and Windows file systems do), or with `enums`, `views` and `ignore`,
/// get a `_2`, `_3`, ... suffix.
pub fn split_files(schema: &Schema, split: Split) -> Vec<SchemaFile> {
    let only = |f: &dyn Fn(&mut Schema)| {
        let mut s = Schema::default();
        f(&mut s);
        ruin_hcl::to_hcl(&s).trim_end().to_string() + "\n"
    };
    if split == Split::None {
        let mut holds = vec![plural(schema.tables.len(), "table")];
        if !schema.enums.is_empty() {
            holds.push(plural(schema.enums.len(), "enum"));
        }
        if !schema.views.is_empty() {
            holds.push(plural(schema.views.len(), "view"));
        }
        if !schema.roles.is_empty() {
            holds.push(plural(schema.roles.len(), "role"));
        }
        if !schema.ignore.is_empty() {
            holds.push("the ignore block".into());
        }
        return vec![SchemaFile {
            name: "schema.hcl".into(),
            hcl: ruin_hcl::to_hcl(schema),
            holds: holds.join(", "),
        }];
    }

    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in schema.tables.keys() {
        groups.entry(name.clone()).or_default().push(name.clone());
    }
    if split == Split::Prefix {
        let prefix = |n: &str| n.split_once('_').map(|(p, _)| p.to_string()).filter(|p| !p.is_empty());
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for name in schema.tables.keys() {
            if let Some(p) = prefix(name) {
                *counts.entry(p).or_default() += 1;
            }
        }
        groups.clear();
        for name in schema.tables.keys() {
            let key = prefix(name).filter(|p| counts[p] > 1).unwrap_or_else(|| name.clone());
            groups.entry(key).or_default().push(name.clone());
        }
    }

    let mut taken: BTreeSet<String> =
        ["enums", "views", "virtual_tables", "roles", "ignore"].into_iter().map(String::from).collect();
    let mut files = Vec::new();
    for (key, members) in &groups {
        let name = unique_file_name(key, &mut taken);
        let hcl = only(&|s| {
            for t in members {
                s.tables.insert(t.clone(), schema.tables[t].clone());
            }
        });
        let holds = if members.len() == 1 {
            format!("table {}", members[0])
        } else {
            format!("tables {}", members.join(", "))
        };
        files.push(SchemaFile { name, hcl, holds });
    }
    if !schema.enums.is_empty() {
        let hcl = only(&|s| s.enums = schema.enums.clone());
        files.push(SchemaFile { name: "enums.hcl".into(), hcl, holds: plural(schema.enums.len(), "enum") });
    }
    if !schema.views.is_empty() {
        let hcl = only(&|s| s.views = schema.views.clone());
        files.push(SchemaFile { name: "views.hcl".into(), hcl, holds: plural(schema.views.len(), "view") });
    }
    if !schema.virtual_tables.is_empty() {
        let hcl = only(&|s| s.virtual_tables = schema.virtual_tables.clone());
        files.push(SchemaFile {
            name: "virtual_tables.hcl".into(),
            hcl,
            holds: plural(schema.virtual_tables.len(), "virtual table"),
        });
    }
    if !schema.roles.is_empty() {
        files.push(SchemaFile {
            name: "roles.hcl".into(),
            hcl: ruin_hcl::roles_to_hcl(schema),
            holds: format!("{} and their privileges", plural(schema.roles.len(), "role")),
        });
    }
    if !schema.ignore.is_empty() {
        let hcl = only(&|s| {
            s.ignore = schema.ignore.clone();
            s.unmanaged = schema.unmanaged.clone();
        });
        let count: usize = ObjectKind::ALL.iter().map(|k| schema.ignore.patterns(*k).len()).sum();
        files.push(SchemaFile {
            name: "ignore.hcl".into(),
            hcl,
            holds: format!("{} left unmanaged", plural(count, "object")),
        });
    }
    files
}

/// Roles the database does not manage holding privileges on the adopted tables and views, as
/// `name: select on a, b; insert on c` (superusers and the like left out).
fn hand_made_roles(db: &mut dyn ruin_core::Database, schema: &Schema) -> Result<Vec<String>> {
    if !db.dialect().capabilities().roles {
        return Ok(Vec::new());
    }
    let state = db.read_roles(&[])?;
    let mut by_role: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for g in &state.grants {
        let mine = schema.roles.contains_key(&g.role)
            || state.roles.iter().any(|r| r.name == g.role && r.protected.is_some());
        if mine || (!schema.tables.contains_key(&g.object) && !schema.views.contains_key(&g.object)) {
            continue;
        }
        by_role
            .entry(g.role.clone())
            .or_default()
            .entry(g.privilege.clone())
            .or_default()
            .push(g.object.clone());
    }
    Ok(by_role
        .into_iter()
        .map(|(role, privileges)| {
            let parts: Vec<String> =
                privileges.into_iter().map(|(p, objects)| format!("{p} on {}", objects.join(", "))).collect();
            format!("{role}: {}", parts.join("; "))
        })
        .collect())
}

/// A path for messages, without a leading `./`.
fn shown(path: &Path) -> String {
    path.strip_prefix(".").unwrap_or(path).display().to_string()
}

fn plural(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// `<name>.hcl` with `name` made safe for any file system, unique among `taken` (lowercase).
fn unique_file_name(name: &str, taken: &mut BTreeSet<String>) -> String {
    let mut base: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' })
        .take(100)
        .collect();
    if base.starts_with('.') || base.is_empty() {
        base.insert(0, '_');
    }
    // Device names Windows reserves whatever the extension.
    const RESERVED: [&str; 6] = ["con", "prn", "aux", "nul", "com1", "lpt1"];
    if RESERVED.contains(&base.to_ascii_lowercase().as_str()) {
        base.push('_');
    }
    let mut candidate = base.clone();
    let mut n = 2;
    while !taken.insert(candidate.to_ascii_lowercase()) {
        candidate = format!("{base}_{n}");
        n += 1;
    }
    format!("{candidate}.hcl")
}

/// The URL as written to ruin.toml: any password replaced by `${var}`.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfigUrl {
    pub url: String,
    /// The variable now holding the password, when the URL had one.
    pub password_var: Option<String>,
}

/// Replaces a password in `url` (`user:password@` in the authority, or a `password=` query
/// parameter) with `${var}`. A password that is already a `${...}` reference is kept.
pub fn redact_url(url: &str, var: &str) -> ConfigUrl {
    let reference = format!("${{{var}}}");
    let is_reference = |s: &str| s.starts_with("${") && s.ends_with('}') && !s[2..].contains("${");
    let mut used = false;
    let Some(scheme_end) = url.find("://") else {
        return ConfigUrl { url: url.to_string(), password_var: None };
    };
    let rest_start = scheme_end + 3;
    let rest = &url[rest_start..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let mut out = url[..rest_start].to_string();
    match authority.rfind('@') {
        Some(at) => {
            let userinfo = &authority[..at];
            match userinfo.split_once(':') {
                Some((user, password)) if !password.is_empty() && !is_reference(password) => {
                    out.push_str(user);
                    out.push(':');
                    out.push_str(&reference);
                    used = true;
                }
                _ => out.push_str(userinfo),
            }
            out.push_str(&authority[at..]);
        }
        None => out.push_str(authority),
    }
    let tail = &rest[authority_end..];
    match tail.split_once('?') {
        Some((path, query)) => {
            let (query, fragment) = match query.split_once('#') {
                Some((q, f)) => (q, Some(f)),
                None => (query, None),
            };
            out.push_str(path);
            out.push('?');
            let params: Vec<String> = query
                .split('&')
                .map(|param| match param.split_once('=') {
                    Some((key, value))
                        if key.eq_ignore_ascii_case("password")
                            && !value.is_empty()
                            && !is_reference(value) =>
                    {
                        used = true;
                        format!("{key}={reference}")
                    }
                    _ => param.to_string(),
                })
                .collect();
            out.push_str(&params.join("&"));
            if let Some(f) = fragment {
                out.push('#');
                out.push_str(f);
            }
        }
        None => out.push_str(tail),
    }
    ConfigUrl { url: out, password_var: used.then(|| var.to_string()) }
}

/// `RUIN_<ENV>_DB_PASSWORD`.
pub fn password_var(env: &str) -> String {
    let env: String =
        env.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("RUIN_{env}_DB_PASSWORD")
}

/// A project name suggested by the URL: the database name, or a SQLite file's stem.
pub fn suggested_project(url: &str) -> Option<String> {
    let name = match url.split_once("://") {
        Some((scheme, rest)) if scheme != "sqlite" => {
            let path = rest.split(['?', '#']).next().unwrap_or_default();
            let (_, db) = path.split_once('/')?;
            db.trim_matches('/').to_string()
        }
        _ if url.contains(":memory:") => return None,
        _ => {
            let path = url.strip_prefix("sqlite://").unwrap_or(url);
            Path::new(path).file_stem()?.to_string_lossy().into_owned()
        }
    };
    let name: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '_' })
        .collect();
    let name = name.trim_matches('_').to_string();
    (!name.is_empty() && name != "memory" && !name.contains("${")).then_some(name)
}

/// A SQLite URL with a relative path, rewritten for a ruin.toml in `dir`: ruin resolves the path
/// from where it runs, which will be that directory.
fn sqlite_url_for(url: &str, dir: &Path) -> String {
    let Some(path) = url.strip_prefix("sqlite://").or_else(|| (!url.contains("://")).then_some(url)) else {
        return url.to_string();
    };
    if path.starts_with(':') || path.contains("${") || Path::new(path).is_absolute() || dir == Path::new(".")
    {
        return url.to_string();
    }
    let (Ok(file), Ok(cwd)) =
        (std::fs::canonicalize(path), std::env::current_dir().and_then(std::fs::canonicalize))
    else {
        return url.to_string();
    };
    format!("sqlite://{}", relative_to(&file, &normalize(&cwd.join(dir))).display())
}

/// `path` without `.` and `..` components (lexically).
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `path` relative to `base` (both absolute), with `..` where needed.
fn relative_to(path: &Path, base: &Path) -> PathBuf {
    let (p, b): (Vec<_>, Vec<_>) = (path.components().collect(), base.components().collect());
    let common = p.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out: PathBuf = b[common..].iter().map(|_| "..").collect();
    out.extend(&p[common..]);
    out
}

fn toml_string(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// ruin.toml's text: new, or `existing` with `[env.<env>]`'s url and schema replaced (and the
/// project set, when given), keeping everything else.
fn config_text(
    existing: Option<&str>,
    env: &str,
    url: &str,
    project: Option<&str>,
    suggestion: Option<&str>,
) -> Result<String> {
    if let Some(existing) = existing {
        let mut doc: toml_edit::DocumentMut = existing.parse().context("parsing the existing ruin.toml")?;
        if let Some(project) = project {
            doc["project"] = toml_edit::value(project);
        }
        if !doc.contains_key("env") {
            let mut envs = toml_edit::Table::new();
            envs.set_implicit(true);
            doc.insert("env", toml_edit::Item::Table(envs));
        }
        let envs = doc["env"].as_table_mut().context("`env` in ruin.toml is not a table")?;
        if !envs.contains_key(env) {
            envs.insert(env, toml_edit::Item::Table(toml_edit::Table::new()));
        }
        let table =
            envs[env].as_table_mut().with_context(|| format!("`env.{env}` in ruin.toml is not a table"))?;
        table["url"] = toml_edit::value(url);
        table["schema"] = toml_edit::value("schema");
        return Ok(doc.to_string());
    }
    let mut out = String::from("# Written by `ruin init --from-db`.\n");
    match (project, suggestion) {
        (Some(p), _) => out.push_str(&format!("project = {}\n", toml_string(p))),
        (None, Some(s)) => out.push_str(&format!(
            "# Name the project so each database records whose it is, and plans refuse the wrong one:\n\
             # project = {}\n",
            toml_string(s)
        )),
        (None, None) => {}
    }
    out.push_str(&format!("\n[env.{env}]\nurl    = {}\nschema = \"schema\"\n", toml_string(url)));
    Ok(out)
}

pub fn run(cli: &Cli, args: &InitArgs) -> Result<()> {
    if cli.url.is_some() || cli.schema.is_some() {
        bail!(
            "`ruin init` takes the database as --from-db <url> and writes the schema to <dir>/schema; drop --url/--schema"
        );
    }
    let dir = args.dir;
    let config_path = dir.join("ruin.toml");
    let schema_dir = dir.join("schema");
    let schema_has_files = std::fs::read_dir(&schema_dir).is_ok_and(|mut d| d.next().is_some());
    if !args.force && (config_path.exists() || schema_has_files) {
        let what: Vec<String> = [(config_path.exists(), &config_path), (schema_has_files, &schema_dir)]
            .into_iter()
            .filter(|(exists, _)| *exists)
            .map(|(_, p)| shown(p))
            .collect();
        bail!(
            "{} already {}: refusing to overwrite. Pass --force to write over the files init writes \
             (it never deletes others; an existing ruin.toml keeps its other settings), or use --dir.",
            what.join(" and "),
            if what.len() == 1 { "exists" } else { "exist" }
        );
    }

    // Connect with any `${VAR}` in the URL filled in; write it as given.
    let connect_url = expand_env_vars(args.from_db, &|name| std::env::var(name).ok()).context("--from-db")?;
    let mut db = registry::connect(&connect_url)?;
    let recorded = identity::read(db.as_mut())?;

    // A database ruin already claimed says which project and environment it belongs to.
    let mut notes = Vec::new();
    let env = match (&cli.env, recorded.as_ref().and_then(|r| r.env.clone())) {
        (Some(e), _) => e.clone(),
        (None, Some(claimed)) => {
            notes.push(format!(
                "the database is claimed by env {claimed}, so ruin.toml names that environment"
            ));
            claimed
        }
        (None, None) => "dev".to_string(),
    };
    if env.is_empty() || !env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        bail!("environment name `{env}` must be letters, digits, `_` or `-`");
    }
    let project = match (args.project, &recorded) {
        (Some(p), _) => Some(p.to_string()),
        (None, Some(rec)) => {
            notes.push(format!("the database is claimed by project {}, so ruin.toml names it", rec.project));
            Some(rec.project.clone())
        }
        (None, None) => None,
    };
    if let (Some(rec), Some(project)) = (&recorded, &project) {
        let target = identity::Claim { project: project.clone(), env: Some(env.clone()) };
        if identity::check(Some(rec), &target).is_some() {
            notes.push(format!(
                "! the database is claimed by {}, not {target}: `ruin plan` will refuse it until you fix the \
                 names or pass --reclaim",
                rec.claim()
            ));
        }
    }

    // Before reading anything: adopting a table trusts what is on it. Refused like `plan` (unless
    // allowed); a trigger ruin didn't make is only warned about, as adopting it is the user's call
    // (an `ignore` rule for it keeps `plan` from refusing it).
    db.set_trust(ruin_core::Trust {
        allowed: args.allow_untrusted_roles,
        roles: args.trusted_roles.clone(),
        ignore: Default::default(),
    });
    let findings = db.untrusted_roles(None)?;
    let (triggers, others): (Vec<_>, Vec<_>) = findings.iter().partition(|f| f.trigger.is_some());
    // `ruin plan` will refuse what was only warned about here (triggers get `ignore` rules below).
    let plan_refuses = !others.is_empty();
    if !others.is_empty() {
        let list = others.iter().map(|f| format!("  - {}", f.message)).collect::<Vec<_>>().join("\n");
        if args.allow_untrusted_roles {
            eprintln!("Warning: roles ruin's role doesn't trust could run code as it here:\n{list}\n");
        } else {
            anyhow::bail!(
                "refusing to adopt: roles ruin's role doesn't trust could run code as it here:\n{list}\nFix these \
                 (see docs/design/security.md), or pass --allow-untrusted-roles to go ahead anyway"
            );
        }
    }
    if !triggers.is_empty() {
        eprintln!(
            "Warning: triggers ruin didn't make run as ruin's role when it writes their tables. The schema files \
             get an `ignore` rule for each (in the ignore block), so `ruin plan` accepts them; drop the rule for \
             any you don't trust, and `ruin plan` refuses it:"
        );
        for f in &triggers {
            eprintln!("  - {}", f.message);
        }
    }
    let (dumped, notes) = state::dump_state_with_notes(db.as_mut())?;
    for note in &notes {
        eprintln!("Note: {note}");
    }
    let mut adoption = adopt(dumped, args.tables, args.exclude);
    // The triggers warned about above get `ignore` rules, so the adopted files plan without hand
    // edits; each is listed in the files, for the user to drop if they don't trust it.
    for (table, trigger) in triggers.iter().filter_map(|f| f.trigger.as_ref()) {
        let rule = format!("{table}.{trigger}");
        let rules = adoption.schema.ignore.patterns_mut(ruin_core::ignore::ObjectKind::Trigger);
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    let hand_made = hand_made_roles(db.as_mut(), &adoption.schema)?;
    let files = split_files(&adoption.schema, args.split);

    let url = redact_url(&sqlite_url_for(args.from_db, dir), &password_var(&env));
    let suggestion = if project.is_none() { suggested_project(&connect_url) } else { None };
    let existing = if config_path.exists() {
        Some(
            std::fs::read_to_string(&config_path)
                .with_context(|| format!("reading {}", config_path.display()))?,
        )
    } else {
        None
    };
    let config = config_text(existing.as_deref(), &env, &url.url, project.as_deref(), suggestion.as_deref())?;
    toml::from_str::<Config>(&config)
        .context("the ruin.toml init would write does not parse (a bug in ruin init)")?;

    // Write.
    std::fs::create_dir_all(&schema_dir).with_context(|| format!("creating {}", schema_dir.display()))?;
    std::fs::write(&config_path, &config).with_context(|| format!("writing {}", config_path.display()))?;
    let mut written: Vec<(PathBuf, String)> = vec![(
        config_path.clone(),
        match &url.password_var {
            Some(var) => format!("[env.{env}], the password replaced by ${{{var}}}"),
            None => format!("[env.{env}]"),
        },
    )];
    for file in &files {
        let path = schema_dir.join(&file.name);
        std::fs::write(&path, &file.hcl).with_context(|| format!("writing {}", path.display()))?;
        written.push((path, file.holds.clone()));
    }
    let ours: BTreeSet<&str> = files.iter().map(|f| f.name.as_str()).collect();
    let others: Vec<String> = std::fs::read_dir(&schema_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".hcl") && !ours.contains(n.as_str()))
        .collect();

    // What ruin can't model, on stderr (as `ruin dump` does).
    let refused: Vec<&Unmanaged> = adoption.schema.unmanaged.iter().filter(|u| u.refused).collect();
    if !refused.is_empty() {
        eprintln!(
            "ruin init: {} object(s) ruin can't represent are left unmanaged, in schema/ignore.hcl:",
            refused.len()
        );
        for u in &refused {
            eprintln!("  - {u}");
        }
    }

    let display_url = &url.url;
    println!("Read {display_url} (read-only: nothing was written to the database, and it is not claimed).\n");
    for note in &notes {
        println!("Note: {note}.");
    }
    if !notes.is_empty() {
        println!();
    }
    println!("Wrote:");
    let width = written.iter().map(|(p, _)| shown(p).len()).max().unwrap_or(0);
    for (path, holds) in &written {
        println!("  {:<width$}  {holds}", shown(path));
    }
    if !others.is_empty() {
        println!(
            "\nKept (not written by init, loaded with the rest): {}",
            others.iter().map(|o| format!("schema/{o}")).collect::<Vec<_>>().join(", ")
        );
    }
    let s = &adoption.schema;
    let pending = if adoption.unadopted.is_empty() {
        String::new()
    } else {
        format!(" Not adopted yet: {}.", plural(adoption.unadopted.len(), "table"))
    };
    let virtual_tables = if s.virtual_tables.is_empty() {
        String::new()
    } else {
        format!(", {}", plural(s.virtual_tables.len(), "virtual table"))
    };
    println!(
        "\nAdopted: {}, {}, {}{virtual_tables}.{pending}",
        plural(s.tables.len(), "table"),
        plural(s.views.len(), "view"),
        plural(s.enums.len(), "enum")
    );
    for p in &adoption.unmatched {
        println!("Warning: --table {p:?} matches no table.");
    }
    let listed: Vec<&Unmanaged> = s.unmanaged.iter().filter(|u| u.reason.is_some()).collect();
    if !listed.is_empty() {
        println!("\nLeft unmanaged (ruin never creates, changes or drops them):");
        for u in &listed {
            println!("  - {u}");
        }
    }
    if !hand_made.is_empty() {
        println!(
            "\nRoles made outside ruin hold privileges on adopted tables (ruin leaves them alone):\n{}\nTo manage one, \
             declare it with `role` and `grant` blocks (in schema/roles.hcl, say); the next apply adopts it.",
            hand_made.iter().map(|r| format!("  - {r}")).collect::<Vec<_>>().join("\n")
        );
    }
    if !adoption.tools.is_empty() {
        let mut by_tool: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (table, tool) in &adoption.tools {
            by_tool.entry(tool).or_default().push(table);
        }
        let found: Vec<String> =
            by_tool.iter().map(|(tool, t)| format!("{tool} ({})", t.join(", "))).collect();
        println!(
            "\nOther migration tools: {}. Their bookkeeping is ignored, so ruin can coexist with them while you \
             move over: keep running their pending migrations, then `ruin plan` shows what they changed for you \
             to copy into the schema files; once the schema files are the source of truth, stop writing new \
             migrations there.",
            found.join("; ")
        );
    }

    // The acceptance test: the written files, planned against the database they came from.
    let loaded = ruin_hcl::load(&schema_dir, &Default::default()).with_context(|| {
        let kept = if others.is_empty() {
            String::new()
        } else {
            format!(" (with files init did not write: {})", others.join(", "))
        };
        format!("the schema files in {}{kept} do not load", shown(&schema_dir))
    })?;
    let current = state::current_state_for(db.as_mut(), &loaded.schema)?;
    let options = plan_options(db.as_mut(), &current, &loaded, false, crate::StageMoves::default())?;
    let plan = ruin_core::plan(&current, &loaded.schema, db.dialect(), &options)?;
    println!();
    print_warnings(&loaded);
    if !plan.is_empty() {
        println!("Check failed: the schema files do not plan clean against the database they came from:\n");
        print_plan(&plan, db.dialect());
        println!(
            "\nThe files are written; fix them (or add the objects above to schema/ignore.hcl) until \
             `ruin plan` says \"No changes\". Please report what init got wrong."
        );
        std::process::exit(2);
    }
    println!("Check: the schema files plan clean against the database (\"No changes\").");

    println!("\nNext:");
    let cd = if dir == Path::new(".") { String::new() } else { format!("cd {} && ", dir.display()) };
    if let Some(var) = &url.password_var {
        println!(
            "  export {var}='<password>'   # the password as in the URL you passed (percent-encoded); \
             nothing secret is in ruin.toml"
        );
    }
    let e = if env == "dev" { String::new() } else { format!(" -e {env}") };
    if plan_refuses {
        println!(
            "  {cd}ruin plan{e}                # refuses until the findings warned about above are fixed (or the \
             roles trusted with --trust-role, the triggers allowed with an ignore rule); then says \"No changes\""
        );
    } else {
        println!("  {cd}ruin plan{e}                # should say \"No changes\"");
    }
    if project.is_none() {
        match &suggestion {
            Some(s) => println!(
                "  set `project = \"{s}\"` in ruin.toml (or another name) so databases record which project \
                 they belong to; the first `ruin apply` claims the database"
            ),
            None => println!(
                "  set `project = \"...\"` in ruin.toml so databases record which project they belong to"
            ),
        }
    } else {
        println!(
            "  ruin apply{e}               # once, to claim the database for {} (no schema changes)",
            project.as_deref().unwrap_or_default()
        );
    }
    println!("  git add ruin.toml schema && git commit -m \"Adopt the database with ruin\"");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_become_variables() {
        let r = redact_url("postgres://app:s3cr%40t@db.example:5432/shop?sslmode=require", "V");
        assert_eq!(r.url, "postgres://app:${V}@db.example:5432/shop?sslmode=require");
        assert_eq!(r.password_var.as_deref(), Some("V"));
        // `@` left unencoded in a password: the last one ends the user info.
        assert_eq!(redact_url("mysql://u:p@ss@h/db", "V").url, "mysql://u:${V}@h/db");
        let r = redact_url("postgres://h/db?user=u&password=x&sslmode=disable", "V");
        assert_eq!(r.url, "postgres://h/db?user=u&password=${V}&sslmode=disable");
        for kept in
            ["postgres://u@h/db", "postgres://u:${PW}@h/db", "sqlite://dev.db", "dev.db", "postgres://h"]
        {
            let r = redact_url(kept, "V");
            assert_eq!((r.url.as_str(), r.password_var), (kept, None));
        }
        assert_eq!(password_var("dev"), "RUIN_DEV_DB_PASSWORD");
        assert_eq!(password_var("eu-prod"), "RUIN_EU_PROD_DB_PASSWORD");
    }

    #[test]
    fn projects_are_suggested_from_the_database_name() {
        assert_eq!(suggested_project("postgres://u:p@h:5432/Shop_DB?x=1").as_deref(), Some("shop_db"));
        assert_eq!(suggested_project("sqlite://data/legacy.db").as_deref(), Some("legacy"));
        assert_eq!(suggested_project("postgres://h"), None);
        assert_eq!(suggested_project("sqlite::memory:"), None);
    }

    #[test]
    fn file_names_are_safe_and_distinct() {
        let mut taken: BTreeSet<String> =
            ["enums", "views", "ignore"].into_iter().map(String::from).collect();
        let names: Vec<String> =
            ["users", "Users", "Order Items", "order_items", "views", "../x", "con", ".hidden"]
                .iter()
                .map(|n| unique_file_name(n, &mut taken))
                .collect();
        assert_eq!(
            names,
            [
                "users.hcl",
                "Users_2.hcl",
                "Order_Items.hcl",
                "order_items_2.hcl",
                "views_2.hcl",
                "_.._x.hcl",
                "con_.hcl",
                "_.hidden.hcl"
            ]
        );
        assert!(names.iter().all(|n| !n.contains('/')));
    }
}
