//! Repository automation for `s2-kit`.
//!
//! ```text
//! cargo xtask vendor-specs        copy the official specifications into schema/
//! cargo xtask gen-schema-table    regenerate src/schema/table.rs from schema/s2-json
//! cargo xtask check-docs          check the model against the standard's own field docs
//! cargo xtask gen-model-reference write the data-model reference pages of the site
//! cargo xtask render-rules        write the rule catalogue page of the site
//! cargo xtask gen-conformance     write the conformance statement page of the site
//! cargo xtask gen-site-examples   turn the website's code blocks into doctests
//! cargo xtask all                 everything above, in order
//! ```
//!
//! The upstream repositories are read from a reference directory (see [`reference_dir`]):
//! `$S2_REFERENCE` when set, else the gitignored `concepts/reference/` of this checkout.
//! It holds clones of `s2-json`, `s2-connect` and `s2-documentation`, and the peers of
//! `interop` under `implementations/`.
//!
//! `all` skips `gen-model-reference` and `check-docs` when `s2-documentation` is absent
//! there, so a contributor without it can still regenerate the rest. CI therefore runs
//! those two by name, where a missing clone is an error rather than a shrug.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

mod site_examples;

fn main() -> Result<()> {
    let task = std::env::args().nth(1).unwrap_or_else(|| "all".into());
    let root = repo_root()?;
    match task.as_str() {
        "vendor-specs" => vendor_specs(&root),
        "gen-schema-table" => gen_schema_table(&root),
        "check-docs" => check_docs(&root),
        "gen-model-reference" => gen_model_reference(&root),
        "render-rules" => render_rules(&root),
        "gen-conformance" => gen_conformance(&root),
        "gen-site-examples" => gen_site_examples(&root),
        "interop" => interop(&root),
        "all" => {
            gen_schema_table(&root)?;
            render_rules(&root)?;
            gen_conformance(&root)?;
            gen_site_examples(&root)?;
            gen_model_reference(&root).or_else(skip_if_no_specs)?;
            check_docs(&root).or_else(skip_if_no_specs)
        }
        other => bail!(
            "unknown task {other:?}; try vendor-specs, gen-schema-table, render-rules, gen-conformance, gen-site-examples, check-docs, gen-model-reference, interop, all"
        ),
    }
}

/// Turn the website's runnable code blocks into doctests.
///
/// The README is already checked this way (`lib.rs` includes it under `cfg(doctest)`);
/// the guides were not, and a guide whose first snippet does not compile is worse than no
/// guide at all.
fn gen_site_examples(root: &Path) -> Result<()> {
    let count = site_examples::generate(root).context("writing src/site_doctests.rs")?;
    println!("wrote src/site_doctests.rs ({count} runnable blocks from the site)");
    Ok(())
}

fn skip_if_no_specs(e: anyhow::Error) -> Result<()> {
    if e.to_string().contains(MISSING_REFERENCE) {
        eprintln!("skipping: {e}");
        Ok(())
    } else {
        Err(e)
    }
}

/// Every "this upstream clone is not there" error contains this, so `all` can tell a
/// missing clone (skip) from a broken one (fail).
const MISSING_REFERENCE: &str = "is not present in the reference directory";

/// Where the upstream S2 repositories live: `$S2_REFERENCE` when set, else the gitignored
/// `concepts/reference/` of this checkout. Expected inside: `s2-json/` (a full clone, for
/// its `v0.0.2-beta` tag), `s2-connect/`, `s2-documentation/`, and the `interop` peers
/// under `implementations/`.
fn reference_dir(root: &Path) -> PathBuf {
    std::env::var_os("S2_REFERENCE")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("concepts/reference"))
}

fn repo_root() -> Result<PathBuf> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    Ok(manifest
        .parent()
        .context("xtask has no parent directory")?
        .to_path_buf())
}

// ---------------------------------------------------------------------------
// vendor-specs
// ---------------------------------------------------------------------------

/// Copies the official schemas into `schema/s2-json`, with their licence, which Apache-2.0
/// §4(a) requires.
///
/// `profiles/v0.0.2-beta` holds the files that differ at that tag of the same repository. It
/// is read from git, because a checkout can only be at one tag at a time.
fn vendor_specs(root: &Path) -> Result<()> {
    let specs = reference_dir(root).join("s2-json");
    if !specs.exists() {
        bail!(
            "s2-json {MISSING_REFERENCE} ({}); clone it there first, or set $S2_REFERENCE",
            specs.display()
        );
    }
    check_upstream_tags(&specs)?;
    let target = root.join("schema/s2-json");

    // Everything from git objects at the release tags, never from the working tree:
    // upstream `main` moves between releases (it gained two `ControlType` description
    // fixes after `v1.0.0`), and a vendored tree that follows `main` stops being the
    // version the crate claims to speak — and turns CI red on someone else's commit.
    let current = s2_kit::types::WireProfile::V1_0_0.connect_version_str();
    let mut copied = 0usize;
    for dir in ["messages", "schemas"] {
        let to = target.join(dir);
        std::fs::create_dir_all(&to)?;
        for file in git_ls(&specs, current, dir)? {
            if Path::new(&file).extension().is_some_and(|e| e == "json") {
                let bytes = git_show(&specs, current, &format!("{dir}/{file}"))?;
                std::fs::write(to.join(&file), bytes)?;
                copied += 1;
            }
        }
    }

    // The licence travels with the files it covers.
    std::fs::write(
        target.join("LICENSE"),
        git_show(&specs, current, "LICENSE")?,
    )
    .context("writing the upstream LICENSE, which Apache-2.0 §4(a) requires")?;

    // The beta profile: the files where the older tag differs.
    let beta_tag = s2_kit::types::WireProfile::V0_0_2Beta.connect_version_str();
    let beta = target.join("profiles").join(beta_tag);
    std::fs::create_dir_all(&beta)?;
    for file in BETA_PROFILE_FILES {
        let bytes = git_show(&specs, beta_tag, &format!("s2-json-schema/messages/{file}"))?;
        std::fs::write(beta.join(file), bytes)?;
        copied += 1;
    }

    let revision = git_revision(&specs, current).unwrap_or_else(|| "unknown".to_string());
    write_schema_readme(&target, &format!("tag `{current}`, commit `{revision}`"))?;
    println!("vendored {copied} files into schema/s2-json from s2-json {current} ({revision})");
    Ok(())
}

/// The files that differ between the two tagged versions.
///
/// One, today. If a third version ever moves a second field,
/// this list is where that becomes visible rather than a surprise.
const BETA_PROFILE_FILES: &[&str] = &["DDBC.SystemDescription.schema.json"];

/// Fails if `s2-json` carries a release tag this crate has no wire profile for.
///
/// A new S2 JSON version is a new row in the profile table (D5) and, if its shape
/// differs, a new overlay; a version nobody notices is a peer that cannot connect. CI
/// runs this against a fresh clone on every push, so the first change after a new
/// upstream tag turns the `generated` job red rather than waiting to be read about.
fn check_upstream_tags(specs: &Path) -> Result<()> {
    let output = std::process::Command::new("git")
        .args(["-C", &specs.to_string_lossy(), "tag", "--list", "v*"])
        .output()
        .context("running git to list the s2-json tags")?;
    if !output.status.success() {
        bail!(
            "git tag failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let tags = String::from_utf8_lossy(&output.stdout);
    // Tags older than the oldest profile predate what this crate speaks (`v0.0.1-beta`).
    let oldest = s2_kit::types::WireProfile::ALL
        .iter()
        .filter_map(|p| version_order(p.connect_version_str()))
        .min()
        .context("a wire profile with an unparseable version")?;
    let unknown: Vec<&str> = tags
        .lines()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .filter(|t| version_order(t).is_none_or(|v| v >= oldest))
        .filter(|t| {
            s2_kit::types::ProtocolVersion::from(*t)
                .wire_profile()
                .is_none()
        })
        .collect();
    if !unknown.is_empty() {
        bail!(
            "s2-json has release tags with no wire profile: {}. Diff the schemas against the \
             nearest known tag, add a `WireProfile` variant (and an overlay if the shape \
             differs), and record it in concepts/DECISIONS.md",
            unknown.join(", ")
        );
    }
    let known = s2_kit::types::WireProfile::ALL.len();
    let seen = tags.lines().filter(|t| !t.trim().is_empty()).count();
    if seen < known {
        bail!(
            "s2-json has {seen} release tags but this crate speaks {known} profiles; \
             is the clone shallow? `vendor-specs` needs the full history"
        );
    }
    Ok(())
}

/// `v1.2.3[-pre]` as a sortable key; a pre-release sorts before its release.
fn version_order(tag: &str) -> Option<(u64, u64, u64, bool)> {
    let tag = tag.strip_prefix('v').unwrap_or(tag);
    let (core, pre) = tag.split_once('-').map_or((tag, false), |(c, _)| (c, true));
    let mut parts = core.split('.').map(str::parse::<u64>);
    let (major, minor, patch) = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, !pre))
}

/// The bytes of `path` at `tag`. A shallow clone has no tags, so says so.
fn git_show(repo: &Path, tag: &str, path: &str) -> Result<Vec<u8>> {
    let output = std::process::Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "show",
            &format!("{tag}:{path}"),
        ])
        .output()
        .context("running git show")?;
    if !output.status.success() {
        bail!(
            "{} has no {tag}:{path} (a shallow clone has no tags): {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

/// The file names directly under `dir` at `tag`.
fn git_ls(repo: &Path, tag: &str, dir: &str) -> Result<Vec<String>> {
    let output = std::process::Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "ls-tree",
            "--name-only",
            &format!("{tag}:{dir}"),
        ])
        .output()
        .context("running git ls-tree")?;
    if !output.status.success() {
        bail!(
            "{} has no {tag}:{dir}: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

fn git_revision(repo: &Path, rev: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args([
            "-C",
            &repo.to_string_lossy(),
            "rev-parse",
            &format!("{rev}^{{commit}}"),
        ])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Says what is vendored, from where, and under what licence.
///
/// A directory of somebody else's Apache-2.0 files in the middle of an MIT-or-Apache crate
/// is exactly the thing a reader — or a licence scanner — needs told explicitly.
fn write_schema_readme(target: &Path, revision: &str) -> Result<()> {
    let readme = format!(
        concat!(
            "# Vendored S2 JSON schemas\n\n",
            "@generated by `cargo xtask vendor-specs` — do not edit.\n\n",
            "Everything in this directory is a verbatim copy of\n",
            "[flexiblepower/s2-json](https://github.com/flexiblepower/s2-json),\n",
            "© FlexiblePower Alliance Network, distributed under the **Apache License\n",
            "2.0** — see `LICENSE`, which is upstream's own copy. It is **not** covered\n",
            "by this crate's `MIT OR Apache-2.0`.\n\n",
            "Vendored from {}.\n\n",
            "| Path | What |\n|---|---|\n",
            "| `messages/` | The 36 message schemas of S2 JSON v1.0.0 |\n",
            "| `schemas/` | The component schemas they reference |\n",
            "| `profiles/v0.0.2-beta/` | The files that differ at the `v0.0.2-beta` tag — one, today |\n",
            "| `LICENSE` | Upstream's licence, copied because Apache-2.0 §4(a) requires it |\n\n",
            "### Why the licence is copied rather than linked\n\n",
            "Because Apache-2.0 makes it a condition of redistributing the files at all:\n\n",
            "> **4. Redistribution.** You may reproduce and distribute copies of the Work\n",
            "> … provided that You meet the following conditions:\n",
            "> **(a)** You must *give* any other recipients of the Work … *a copy of this\n",
            "> License*.\n\n",
            "A link in a README is a pointer, not a copy, and it fails in both directions\n",
            "that matter. Someone who downloads the `.crate` from crates.io receives the\n",
            "schemas in the tarball — if the licence is not in there with them, they have\n",
            "received the Work without its licence. And a URL stops resolving when a\n",
            "repository is renamed, moved or deleted, while the obligation does not lapse\n",
            "with it.\n\n",
            "It costs about 4 KB compressed, a little over 1% of the published crate.\n\n",
            "### About that `[yyyy]` in `LICENSE`\n\n",
            "`LICENSE` ends with an `APPENDIX: How to apply the Apache License to your\n",
            "work`, whose boilerplate reads `Copyright [yyyy] [name of copyright owner]`.\n",
            "Leave it. That file is **upstream's**, redistributed byte for byte under\n",
            "Apache-2.0 §4(a); editing it would be editing somebody else's licence, and\n",
            "`tests/vendoring.rs` fails if anyone does. Upstream's copyright holder is\n",
            "named above, which is the part that is ours to write.\n\n",
            "## Why they are committed rather than fetched\n\n",
            "* The crate must build and test **offline**. docs.rs has no network, and\n",
            "  neither do most CI sandboxes.\n",
            "* A fetched copy makes the tests mean something different from one day to\n",
            "  the next, silently, when upstream changes. A committed one makes that a\n",
            "  reviewable diff.\n",
            "* This crate's central claim is that its hand-written model is *proven*\n",
            "  against the official schemas. Shipping them in the published `.crate`\n",
            "  makes that claim checkable by anyone who downloads it — for about 19 KiB\n",
            "  compressed, which is the whole cost.\n\n",
            "Nothing in `src/` reads them at build time: `src/schema/table.rs` is\n",
            "*generated* from them, and is a few kilobytes of names and array bounds\n",
            "rather than three hundred of JSON. They are used by\n",
            "`tests/model_matches_schema.rs`, which validates every message against them\n",
            "with a real JSON Schema validator, and by `cargo xtask gen-schema-table`.\n\n",
            "To refresh them, clone `s2-json` into the directory `$S2_REFERENCE` names\n",
            "(it must not be a shallow clone — the `v0.0.2-beta` tag is read from git\n",
            "history) and run `cargo xtask vendor-specs`. CI fails if the result differs\n",
            "from what is committed.\n",
        ),
        revision
    );
    std::fs::write(target.join("README.md"), readme)?;
    Ok(())
}

fn ref_name(r: &str) -> String {
    r.rsplit('/')
        .next()
        .unwrap_or(r)
        .trim_end_matches(".schema.json")
        .to_string()
}

fn load_schemas(dir: &Path) -> Result<BTreeMap<String, Value>> {
    load_schemas_from(dir, &["messages", "schemas"])
}

fn load_schemas_from(dir: &Path, subs: &[&str]) -> Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    for sub in subs {
        let d = dir.join(sub);
        for entry in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .trim_end_matches(".schema.json")
                    .to_string();
                let text = std::fs::read_to_string(&path)?;
                let value: Value =
                    serde_json::from_str(&text).with_context(|| format!("parsing {name}"))?;
                out.insert(name, value);
            }
        }
    }
    Ok(out)
}

/// Whether a referenced schema is an object with properties, as opposed to a scalar or
/// an enumeration.
fn is_object(schemas: &BTreeMap<String, Value>, name: &str) -> bool {
    schemas
        .get(name)
        .is_some_and(|s| s.get("properties").is_some())
}

/// The generator's own view of a type, before it becomes Rust source.
///
/// It mirrors `s2_kit::schema::TypeSpec`, but owns its strings: the generator is building
/// the very table that type is read out of, so it cannot borrow from it.
struct TypeSpec {
    name: String,
    /// `Some` when this type is a message, carrying its `message_type` constant.
    message_type: Option<String>,
    properties: Vec<Property>,
}

struct Property {
    name: String,
    required: bool,
    kind: Kind,
}

/// What a property holds, to the depth the decoder and validator need.
enum Kind {
    /// A number, a string, an enumeration — anything with no properties of its own.
    Scalar,
    /// An S2 identifier: a scalar, but one a tool can follow.
    Id,
    /// A nested object, named by its schema.
    Object(String),
    /// An array of scalars, with the schema's `minItems` and `maxItems`.
    ScalarArray(Option<u64>, Option<u64>),
    /// An array of identifiers.
    IdArray(Option<u64>, Option<u64>),
    /// An array of objects, likewise.
    ObjectArray(String, Option<u64>, Option<u64>),
}

fn gen_schema_table(root: &Path) -> Result<()> {
    let dir = root.join("schema/s2-json");
    let schemas = load_schemas(&dir)?;
    let specs = build_specs(&schemas);

    // The one place the two tagged versions differ. Generated rather than hand-written
    // for the same reason the main table is: `DDBC.SystemDescription` carries a property
    // in `v0.0.2-beta` that `v1.0.0` removed, and a lenient decoder reading a beta
    // transcript against the v1.0.0 table would *prune the required field* and then
    // refuse the message for missing it.
    let beta_dir = dir.join("profiles/v0.0.2-beta");
    let beta_schemas = load_schemas_from(&beta_dir, &["."])?;
    // Resolve `$ref`s against the main set: a profile file only overrides the types it
    // redefines, and its references point at the shared component schemas.
    let mut merged = schemas.clone();
    merged.extend(beta_schemas.clone());
    let beta_specs: Vec<TypeSpec> = build_specs(&merged)
        .into_iter()
        .filter(|spec| beta_schemas.contains_key(&spec.name))
        .collect();

    let mut out = String::new();
    writeln!(
        out,
        "// @generated by `cargo xtask gen-schema-table` from schema/s2-json — do not edit.\n\
         //\n\
         // The property table of S2 JSON v1.0.0: every object type, its properties in\n\
         // schema order, which are required, and the bounds on every array. It is what\n\
         // lets the lenient decoder prune unknown properties and the validator check\n\
         // cardinality without anyone transcribing a number by hand.\n"
    )?;
    writeln!(
        out,
        "use super::{{ArrayBounds, Kind, Property, TypeSpec}};\n"
    )?;

    render_types(
        &mut out,
        "TYPES",
        concat!(
            "/// Every object type in S2 JSON v1.0.0, sorted by name.\n",
            "///\n",
            "/// One line per property, which is how a human reads a table; rustfmt would\n",
            "/// explode each of the 550 entries across five lines and make it unreadable,\n",
            "/// so it is asked not to."
        ),
        &specs,
    )?;
    writeln!(out)?;
    render_types(
        &mut out,
        "BETA_TYPES",
        concat!(
            "/// The object types whose shape differs in S2 JSON `v0.0.2-beta`, sorted by\n",
            "/// name.\n",
            "///\n",
            "/// An overlay rather than a second full table: everything not listed here is\n",
            "/// byte-identical between the two tags, and\n",
            "/// [`type_spec_in`](super::type_spec_in) falls through to [`TYPES`]."
        ),
        &beta_specs,
    )?;

    let path = root.join("src/schema/table.rs");
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, out)?;
    println!(
        "wrote {} ({} object types, {} messages, {} beta overrides)",
        path.display(),
        specs.len(),
        specs.iter().filter(|s| s.message_type.is_some()).count(),
        beta_specs.len()
    );
    Ok(())
}

/// Turn a set of loaded schema files into the property table the crate reads.
fn build_specs(schemas: &BTreeMap<String, Value>) -> Vec<TypeSpec> {
    let mut specs: Vec<TypeSpec> = Vec::new();
    for (name, schema) in schemas {
        let Some(props) = schema.get("properties").and_then(Value::as_object) else {
            continue; // a scalar or an enumeration: no property table to build
        };
        let required: BTreeSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let message_type = props
            .get("message_type")
            .and_then(|m| m.get("const"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let mut properties = Vec::new();
        for (prop_name, prop) in props {
            if prop_name == "message_type" {
                continue; // the discriminator is the enum tag, not a field
            }
            let kind = if let Some(r) = prop.get("$ref").and_then(Value::as_str) {
                let target = ref_name(r);
                if target == "ID" {
                    Kind::Id
                } else if is_object(schemas, &target) {
                    Kind::Object(target)
                } else {
                    Kind::Scalar
                }
            } else if prop.get("type").and_then(Value::as_str) == Some("array") {
                let min = prop.get("minItems").and_then(Value::as_u64);
                let max = prop.get("maxItems").and_then(Value::as_u64);
                let items = prop.get("items");
                match items.and_then(|i| i.get("$ref")).and_then(Value::as_str) {
                    Some(r) => {
                        let target = ref_name(r);
                        if target == "ID" {
                            Kind::IdArray(min, max)
                        } else if is_object(schemas, &target) {
                            Kind::ObjectArray(target, min, max)
                        } else {
                            Kind::ScalarArray(min, max)
                        }
                    }
                    None => Kind::ScalarArray(min, max),
                }
            } else {
                Kind::Scalar
            };
            properties.push(Property {
                name: prop_name.clone(),
                required: required.contains(prop_name.as_str()),
                kind,
            });
        }
        specs.push(TypeSpec {
            name: name.clone(),
            message_type,
            properties,
        });
    }
    specs.sort_by(|a, b| a.name.cmp(&b.name));
    specs
}

fn render_types(out: &mut String, name: &str, doc: &str, specs: &[TypeSpec]) -> Result<()> {
    writeln!(out, "{doc}")?;
    writeln!(out, "#[rustfmt::skip]")?;
    writeln!(out, "pub static {name}: &[TypeSpec] = &[")?;
    for spec in specs {
        writeln!(out, "    TypeSpec {{")?;
        writeln!(out, "        name: {:?},", spec.name)?;
        match &spec.message_type {
            Some(m) => writeln!(out, "        message_type: Some({m:?}),")?,
            None => writeln!(out, "        message_type: None,")?,
        }
        writeln!(out, "        properties: &[")?;
        for p in &spec.properties {
            let kind = match &p.kind {
                Kind::Scalar => "Kind::Scalar".to_string(),
                Kind::Id => "Kind::Id".to_string(),
                Kind::Object(t) => format!("Kind::Object({t:?})"),
                Kind::ScalarArray(min, max) => {
                    format!("Kind::ScalarArray({})", bounds(*min, *max))
                }
                Kind::IdArray(min, max) => {
                    format!("Kind::IdArray({})", bounds(*min, *max))
                }
                Kind::ObjectArray(t, min, max) => {
                    format!("Kind::ObjectArray({:?}, {})", t, bounds(*min, *max))
                }
            };
            writeln!(
                out,
                "            Property {{ name: {:?}, required: {}, kind: {} }},",
                p.name, p.required, kind
            )?;
        }
        writeln!(out, "        ],")?;
        writeln!(out, "    }},")?;
    }
    writeln!(out, "];")?;
    Ok(())
}

fn bounds(min: Option<u64>, max: Option<u64>) -> String {
    format!(
        "ArrayBounds {{ min: {}, max: {} }}",
        min.map_or("None".into(), |v| format!("Some({v})")),
        max.map_or("None".into(), |v| format!("Some({v})"))
    )
}

// ---------------------------------------------------------------------------
// render-rules
// ---------------------------------------------------------------------------

/// Zola front matter: a title and a description for every generated page.
///
/// The description becomes the `<meta name="description">`, the OpenGraph summary and the
/// lede of the page.
fn front_matter(title: &str, seo_title: &str, description: &str, weight: Option<usize>) -> String {
    // A description is rendered as plain text, in a `<meta>` tag and as the page's lede.
    // Markdown left in it shows up as literal backticks in search results.
    let description = description.replace(['`', '*'], "");
    let mut out = String::from("+++\n");
    let _ = writeln!(out, "title = {title:?}");
    let _ = writeln!(out, "description = {description:?}");
    if let Some(weight) = weight {
        let _ = writeln!(out, "weight = {weight}");
    }
    let _ = writeln!(
        out,
        "[extra]\nseo_title = {seo_title:?}\ngenerated = true\n+++\n"
    );
    out
}

/// The site's content root.
fn content(root: &Path) -> PathBuf {
    root.join("site/content")
}

/// Writes the rule catalogue page, so the document and the code cannot
/// disagree about which rules exist or how severe they are.
fn render_rules(root: &Path) -> Result<()> {
    let dir = content(root).join("reference");
    std::fs::create_dir_all(&dir)?;
    let count = s2_kit::validate::rules::RULES.len();
    let errors = s2_kit::validate::rules::RULES
        .iter()
        .filter(|r| r.severity == s2_kit::validate::Severity::Error)
        .count();
    let page = format!(
        "{}{}",
        front_matter(
            "Rule catalogue",
            "S2 validation rules",
            &format!(
                "The {count} semantic validation rules for S2 messages: {errors} errors and {} \
                 warnings beyond the JSON Schema, each with its source in the standard.",
                count - errors
            ),
            Some(10),
        ),
        // The generated markdown opens with its own `# Rule catalogue`; the template
        // renders the title, so drop the duplicate.
        strip_leading_h1(&s2_kit::validate::rules_markdown()),
    );
    std::fs::write(dir.join("rules.md"), &page)?;
    println!("wrote site/content/reference/rules.md ({count} rules)");
    Ok(())
}

// ---------------------------------------------------------------------------
// gen-conformance
// ---------------------------------------------------------------------------

/// Writes the conformance page: what this crate implements, derived from the crate.
///
/// The tables come from the message catalogue, the state table, the rule catalogue and the
/// wire profiles.
fn gen_conformance(root: &Path) -> Result<()> {
    use s2_kit::message::MessageKind;
    use s2_kit::types::WireProfile;
    use s2_kit::types::common::{ControlType, EnergyManagementRole};
    use s2_kit::validate::state;

    let mut out = String::new();
    out.push_str(
        "# Conformance statement\n\nWhat s2-kit implements, how it is tested, and what it does not claim. Generated by\n`cargo xtask gen-conformance` — do not edit.\n\n",
    );

    // --- Messages -----------------------------------------------------------
    writeln!(out, "## Messages\n")?;
    writeln!(
        out,
        "All {} messages of S2 JSON v1.0.0 are modelled, validated and routed.\n",
        MessageKind::ALL.len()
    )?;
    writeln!(
        out,
        "| Message | Control type | Sender | Instruction | v1.0.0 | v0.0.2-beta |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|")?;
    for kind in MessageKind::ALL {
        writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} |",
            kind.as_str(),
            kind.control_type()
                .map_or_else(|| "—".to_string(), |c| format!("{c:?}")),
            match kind.sender() {
                Some(EnergyManagementRole::Cem) => "CEM",
                Some(EnergyManagementRole::Rm) => "RM",
                None => "either",
            },
            if kind.is_instruction() { "yes" } else { "—" },
            tick(kind.exists_in(WireProfile::V1_0_0)),
            tick(kind.exists_in(WireProfile::V0_0_2Beta)),
        )?;
    }

    // --- The state table ----------------------------------------------------
    writeln!(out, "\n## State of communication\n")?;
    writeln!(
        out,
        "`S2C §State of communication` as this crate enforces it: what each side may send\nin each state. Both engines refuse an outbound message outside this table at the\ncall site, and answer an inbound one with `INVALID_CONTENT`.\n\nThe first row is not in the standard's table. It applies to a bare WebSocket session,\nwhere the `Handshake` settles the version; S2 Connect does so before the socket opens.\n"
    )?;
    let states: Vec<(String, state::Phase)> = [
        ("negotiating".to_string(), state::Phase::Negotiating),
        ("connected".to_string(), state::Phase::Connected),
    ]
    .into_iter()
    .chain(
        [
            ControlType::PowerEnvelopeBasedControl,
            ControlType::PowerProfileBasedControl,
            ControlType::OperationModeBasedControl,
            ControlType::FillRateBasedControl,
            ControlType::DemandDrivenBasedControl,
            ControlType::NotControllable,
            ControlType::NoSelection,
        ]
        .into_iter()
        .map(|c| (format!("{c:?}"), state::Phase::selected(c))),
    )
    .collect();
    writeln!(out, "| State | CEM may send | RM may send |")?;
    writeln!(out, "|---|---|---|")?;
    for (name, phase) in &states {
        let cem = state::allowed_kinds(*phase, EnergyManagementRole::Cem);
        let rm = state::allowed_kinds(*phase, EnergyManagementRole::Rm);
        writeln!(
            out,
            "| {name} | {} | {} |",
            join_kinds(&cem),
            join_kinds(&rm)
        )?;
    }

    // --- Rules --------------------------------------------------------------
    let rules = s2_kit::validate::rules::RULES;
    let errors = rules
        .iter()
        .filter(|r| r.severity == s2_kit::validate::Severity::Error)
        .count();
    writeln!(out, "\n## Semantic validation\n")?;
    writeln!(
        out,
        concat!(
            "{} rules: {} errors and {} warnings. The [rule catalogue](@/reference/rules.md) lists\n",
            "them; every one has a test that fires it.\n"
        ),
        rules.len(),
        errors,
        rules.len() - errors
    )?;
    let needs_context = rules.iter().filter(|r| r.needs_context).count();
    writeln!(
        out,
        "{needs_context} of them compare a message with what was said earlier, so they fire in a session or\na replayed transcript and not on a single message.\n"
    )?;

    // --- Profiles -----------------------------------------------------------
    writeln!(out, "\n## Wire profiles\n")?;
    writeln!(
        out,
        "| Profile | Protocol version string | Messages |\n|---|---|---|"
    )?;
    for profile in [WireProfile::V1_0_0, WireProfile::V0_0_2Beta] {
        let count = MessageKind::ALL
            .iter()
            .filter(|k| k.exists_in(profile))
            .count();
        writeln!(
            out,
            "| `{profile:?}` | `{}` | {count} |",
            profile.version_str()
        )?;
    }
    let only_beta: Vec<MessageKind> = MessageKind::ALL
        .iter()
        .copied()
        .filter(|k| k.exists_in(WireProfile::V0_0_2Beta) && !k.exists_in(WireProfile::V1_0_0))
        .collect();
    let only_release: Vec<MessageKind> = MessageKind::ALL
        .iter()
        .copied()
        .filter(|k| k.exists_in(WireProfile::V1_0_0) && !k.exists_in(WireProfile::V0_0_2Beta))
        .collect();
    writeln!(
        out,
        "\nOnly in `v1.0.0`: {}.  \nOnly in `v0.0.2-beta`: {}.\n",
        join_kinds(&only_release),
        join_kinds(&only_beta)
    )?;

    // --- What is not claimed ------------------------------------------------
    out.push_str(concat!(
        "\n## S2 Connect\n\n",
        "Discovery, pairing, session initiation and the transport, for both sides, tested\n",
        "client against server over real TLS.\n\n",
        "| Part | State |\n|---|---|\n",
        "| Pairing, both sides, with the per-node rate limit and the mandatory delay | yes |\n",
        "| Session initiation, both sides, with the two-phase token commit | yes |\n",
        "| LAN trust: unverified during pairing, CA-pinned afterwards | yes |\n",
        "| DNS-SD advertise and browse, `_cem` / `_rm` subtypes | yes |\n",
        "| LAN-only operations: `/endpoint`, `/nodes`, `/preparePairing`, `/cancelPreparePairing` | yes |\n",
        "| The same-subnet check those operations require, v4 and v6 | yes |\n",
        "| Long-polling (`/waitForPairing`), both halves: the client holds a request open, the server wakes it | yes |\n",
        "| WAN endpoint registry | no |\n",
        "\n## Interoperability\n\n",
        "**Official Rust crate.** Every one of the 35 messages of `0.0.2-beta`, with every\n",
        "optional field set, is encoded here, re-encoded through the model of `s2energy` and\n",
        "read back. `s2energy` models `ID` as a UUID and reads 18 of the 43 messages in the\n",
        "standard's published walkthroughs; s2-kit reads all 43.\n\n",
        "**Official example Resource Managers.** `cargo xtask interop` runs the CEM of this\n",
        "crate against them over a WebSocket:\n\n",
        "| Peer | Control type | Outcome |\n|---|---|---|\n",
        "| `s2-example-implementations/battery` | FRBC | the peer names an instruction by its `message_id`: `S2-INST-002` |\n",
        "| `s2-example-implementations/pv-installation` | PEBC | the peer publishes a range of `0 .. -2000`: `S2-NUM-002` |\n",
        "| `s2-example-implementations/pv-installation` | NOT_CONTROLABLE | clean |\n",
        "\n## Not claimed\n\n",
        "* **Interoperability of S2 Connect** with another implementation: client and server\n",
        "  are tested against each other only.\n",
        "* **Interoperability in `v1.0.0`.** The peers above speak `0.0.2-beta`; `v1.0.0` is\n",
        "  checked against the official JSON schemas.\n",
        "* **Certification.** There is no S2 certification programme.\n",
    ));

    let dir = content(root).join("reference");
    std::fs::create_dir_all(&dir)?;
    let page = format!(
        "{}{}",
        front_matter(
            "Conformance",
            "S2 conformance of s2-kit",
            "What s2-kit implements of S2 JSON and S2 Connect: messages, state table, wire \
             profiles, interoperability results, and what is not claimed.",
            Some(20),
        ),
        strip_leading_h1(&out),
    );
    std::fs::write(dir.join("conformance.md"), &page)?;
    println!("wrote site/content/reference/conformance.md");
    Ok(())
}

/// Drop a generated document's own `# Title`, which the page template renders instead.
///
/// Two `<h1>`s on a page is the kind of thing that costs nothing to get right and is
/// quietly wrong for both screen readers and search engines.
fn strip_leading_h1(markdown: &str) -> String {
    let rest = markdown.trim_start();
    match rest.strip_prefix("# ") {
        Some(after) => after
            .split_once('\n')
            .map_or(String::new(), |(_, body)| body.trim_start().to_string()),
        None => rest.to_string(),
    }
}

fn tick(yes: bool) -> &'static str {
    if yes { "yes" } else { "—" }
}

fn join_kinds(kinds: &[s2_kit::message::MessageKind]) -> String {
    if kinds.is_empty() {
        return "—".to_string();
    }
    kinds
        .iter()
        .map(|k| format!("`{}`", k.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// The standard's own field documentation
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize)]
struct DocType {
    type_name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    fields: BTreeMap<String, DocField>,
    #[serde(default)]
    variants: BTreeMap<String, DocVariant>,
}

#[derive(Debug, serde::Deserialize)]
struct DocField {
    field_name: String,
    field_type: String,
    #[serde(default)]
    optional: bool,
    #[serde(default)]
    description: String,
}

#[derive(Debug, serde::Deserialize)]
struct DocVariant {
    variant_name: String,
    #[serde(default)]
    description: String,
}

fn load_structured_docs(root: &Path) -> Result<Vec<DocType>> {
    let dir = reference_dir(root).join("s2-documentation/structured-documentation");
    if !dir.exists() {
        bail!(
            "s2-documentation {MISSING_REFERENCE} ({}); clone it to run this task",
            dir.display()
        );
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "toml") {
            let text = std::fs::read_to_string(&path)?;
            let doc: DocType =
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
            out.push(doc);
        }
    }
    out.sort_by(|a, b| a.type_name.cmp(&b.type_name));
    Ok(out)
}

/// Writes the data-model reference: one page per S2 type, from the standard's own text.
fn gen_model_reference(root: &Path) -> Result<()> {
    let docs = load_structured_docs(root)?;
    let dir = content(root).join("reference/model");
    std::fs::create_dir_all(&dir)?;

    let mut index = format!(
        "{}{}",
        front_matter(
            "Data model",
            "S2 data model: all messages and types",
            "Every type of the S2 data model — all 36 messages and their components — \
             field by field, with the descriptions from the standard's own documentation.",
            Some(30),
        ),
        "From the S2 project's `structured-documentation`. Where the API documentation of this\n\
         crate differs, the difference has a number in the [errata](@/docs/errata.md).\n\n\
         | Type | Fields |\n|---|---|\n",
    );

    for doc in &docs {
        let summary = if doc.description.trim().is_empty() {
            format!(
                "The `{}` type of the S2 energy flexibility standard: its fields, their \
                 types, and which are required.",
                doc.type_name
            )
        } else {
            // One sentence, trimmed to something a search result can show whole.
            let text = doc.description.trim().replace('\n', " ");
            let first = text
                .split_once(". ")
                .map_or(text.clone(), |(a, _)| format!("{a}."));
            let first: String = first.chars().take(155).collect();
            if first.chars().count() < 80 {
                format!(
                    "{}. {} in the S2 energy flexibility standard: fields, types and \
                     which are required.",
                    first.trim_end_matches('.'),
                    doc.type_name
                )
            } else {
                first
            }
        };
        let mut page = front_matter(
            &doc.type_name,
            &format!("{} — S2 data model", doc.type_name),
            &summary,
            None,
        );
        if !doc.description.trim().is_empty() {
            page.push_str(doc.description.trim());
            page.push_str("\n\n");
        }
        if !doc.fields.is_empty() {
            page.push_str("| Field | Type | Required | Description |\n|---|---|---|---|\n");
            let mut fields: Vec<_> = doc.fields.values().collect();
            fields.sort_by(|a, b| a.field_name.cmp(&b.field_name));
            for f in fields {
                writeln!(
                    page,
                    "| `{}` | `{}` | {} | {} |",
                    f.field_name,
                    f.field_type,
                    if f.optional { "no" } else { "**yes**" },
                    f.description.trim().replace('\n', " ")
                )?;
            }
        }
        if !doc.variants.is_empty() {
            page.push_str("\n| Value | Description |\n|---|---|\n");
            let mut variants: Vec<_> = doc.variants.values().collect();
            variants.sort_by(|a, b| a.variant_name.cmp(&b.variant_name));
            for v in variants {
                writeln!(
                    page,
                    "| `{}` | {} |",
                    v.variant_name,
                    v.description.trim().replace('\n', " ")
                )?;
            }
        }
        std::fs::write(dir.join(format!("{}.md", doc.type_name)), page)?;
        writeln!(
            index,
            "| [`{}`](@/reference/model/{}.md) | {} |",
            doc.type_name,
            doc.type_name,
            doc.fields.len().max(doc.variants.len())
        )?;
    }
    std::fs::write(dir.join("_index.md"), index)?;
    println!("wrote {} pages to site/content/reference/model", docs.len());
    Ok(())
}

/// Checks the Rust model against the standard's own field documentation.
///
/// The point is that a field can exist in the schema, be documented by the standard, and
/// simply be missing from the Rust struct — and nothing else in the build would notice,
/// because a struct that does not mention a field still round-trips every test fixture
/// that also does not mention it.
fn check_docs(root: &Path) -> Result<()> {
    let docs = load_structured_docs(root)?;
    let rust = rust_model(root)?;

    let mut problems = Vec::new();
    let mut checked = 0usize;
    for doc in &docs {
        // The Rust name drops the control-type prefix: `FRBC.OperationMode` lives at
        // `frbc::OperationMode`.
        let short = doc
            .type_name
            .split_once('.')
            .map_or(doc.type_name.as_str(), |(_, rest)| rest);
        let Some(fields) = rust.get(short) else {
            if !doc.fields.is_empty() {
                problems.push(format!(
                    "{}: documented by the standard, absent from the Rust model",
                    doc.type_name
                ));
            }
            continue;
        };
        for f in doc.fields.values() {
            // `message_type` is the serde tag on the `Message` enum, not a field on any
            // payload struct: it is written and read exactly once, by the discriminant,
            // which is why no message struct carries it.
            if f.field_name == "message_type" {
                continue;
            }
            checked += 1;
            if !fields.contains(&f.field_name) {
                problems.push(format!(
                    "{}.{}: in the standard's documentation, not in the Rust struct",
                    doc.type_name, f.field_name
                ));
            }
        }
    }

    if problems.is_empty() {
        println!("check-docs: {checked} documented fields all present in the Rust model");
        Ok(())
    } else {
        for p in &problems {
            eprintln!("  {p}");
        }
        bail!("{} problems", problems.len())
    }
}

/// A deliberately small reader of `src/types/*.rs`: struct name to the set of wire field
/// names, honouring `#[serde(rename = "...")]`.
fn rust_model(root: &Path) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let dir = root.join("src/types");
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path)?;
            let mut current: Option<String> = None;
            let mut rename: Option<String> = None;
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("pub struct ") {
                    let name = rest.split([' ', '{', '<', ';']).next().unwrap_or_default();
                    current = Some(name.to_string());
                    continue;
                }
                if trimmed == "}" {
                    current = None;
                    rename = None;
                    continue;
                }
                if let Some(name) = current.as_ref() {
                    // `rename` may sit on its own line inside a multi-line `#[serde(...)]`
                    // attribute, which is how every field with a documentation comment
                    // and a rename is actually formatted.
                    if trimmed.contains("rename = \"") {
                        rename = trimmed
                            .split("rename = \"")
                            .nth(1)
                            .and_then(|s| s.split('"').next())
                            .map(str::to_string);
                        continue;
                    }
                    if trimmed.starts_with('#') || trimmed.starts_with(")]") {
                        continue;
                    }
                    if let Some(rest) = trimmed.strip_prefix("pub ")
                        && let Some((field, _)) = rest.split_once(':')
                    {
                        let wire = rename.take().unwrap_or_else(|| field.trim().to_string());
                        out.entry(name.clone()).or_default().insert(wire);
                    }
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// interop
// ---------------------------------------------------------------------------

/// One peer this crate is run against.
struct Peer {
    /// What the matrix calls it.
    name: &'static str,
    /// The crate directory under the reference directory's `implementations/`.
    path: &'static str,
    /// The binary `cargo build --release` produces.
    bin: &'static str,
    /// What to put in `CONTROL_TYPE`.
    control_type: &'static str,
    /// Which S2 control type that selects, for the matrix.
    s2: &'static str,
    /// What this peer does **today**.
    expect: Expect,
}

/// What a row of the matrix is expected to produce.
///
/// Pinning this is what turns a report into a gate. A matrix that simply prints what
/// happened goes red for somebody else's bug — which nobody here can fix, so the build
/// stays red and stops being read. A matrix that asserts *the defect it already knows
/// about* goes red for exactly two things worth waking up for: this crate regressing, and
/// a peer being fixed upstream.
#[derive(Clone, Copy)]
enum Expect {
    /// The conversation completes with no refusal in either direction.
    Clean,
    /// The peer has a defect, and this rule identifier is what catches it.
    ///
    /// The string is the S2 rule id s2-kit answers with. `INTEROP.md` says what the defect
    /// is and why this crate is the one that is right.
    PeerDefect(&'static str),
}

/// The peers that exist and can be run without a container runtime.
///
/// Both are the FlexiblePower **example implementations**, they are Rust, and they build
/// with plain `cargo`. That is deliberate and it is the answer to "why not Docker": the
/// images these ship are `FROM rust:… RUN cargo build`, so a container adds a toolchain
/// download and a layer cache to a build the host can already do — and Docker is not
/// available on GitHub's macOS and Windows runners, where this matrix is worth as much as
/// it is on Linux. `s2-analyzer` and `cem-reference-1` are container-shaped (Python, a
/// database, a frontend) and are the ones a `docker compose` job should add.
const PEERS: &[Peer] = &[
    Peer {
        name: "s2-example-implementations/battery",
        path: "s2-example-implementations/battery",
        bin: "battery",
        control_type: "FRBC",
        s2: "FRBC",
        // Echoes the instruction's `message_id` into
        // `InstructionStatusUpdate.instruction_id`, which the schema defines as "ID of
        // this instruction (as provided by the CEM)" — the instruction's own `id`.
        expect: Expect::PeerDefect("S2-INST-002"),
    },
    Peer {
        name: "s2-example-implementations/pv-installation",
        path: "s2-example-implementations/pv-installation",
        bin: "pv-installation",
        control_type: "PEBC",
        s2: "PEBC",
        // Publishes a LOWER_LIMIT `range_boundary` of `0 .. -2000`, where
        // `S2J schemas/PEBC.AllowedLimitRange.range_boundary` says "The start of the range
        // shall be smaller or equal than the end of the range."
        expect: Expect::PeerDefect("S2-NUM-002"),
    },
    Peer {
        name: "s2-example-implementations/pv-installation",
        path: "s2-example-implementations/pv-installation",
        bin: "pv-installation",
        control_type: "NOT_CONTROLABLE",
        s2: "NOT_CONTROLABLE",
        expect: Expect::Clean,
    },
];

/// Run this crate's CEM against every peer, and write the matrix.
///
/// Self-consistency is not interoperability: every other test in this repository has
/// s2-kit on both ends. This one puts an implementation nobody here wrote on the other
/// side of a real socket.
fn interop(root: &Path) -> Result<()> {
    let reference = reference_dir(root).join("implementations");
    if !reference.is_dir() {
        bail!(
            "implementations/ {MISSING_REFERENCE} ({}); clone the peers there first",
            reference.display()
        );
    }
    // The peers are their own crates and must not be drawn into this workspace, so they
    // are built from a copy outside it. `--manifest-path` would still find the workspace
    // root above them.
    let work = root.join("target/interop");
    std::fs::create_dir_all(&work)?;

    // The copy lives under `target/`, so cargo walks up and finds *this* repository's
    // `.cargo/config.toml` when it builds there. An alias is harmless; a `[build]` or
    // `[target]` section would silently apply this crate's flags to somebody else's
    // source, and the result would look like an interoperability failure.
    let config = root.join(".cargo/config.toml");
    if config.is_file() {
        let text = std::fs::read_to_string(&config)?;
        for section in ["[build]", "[target"] {
            if text.contains(section) {
                bail!(
                    "{} contains a {section} section, which would leak into the peer \
                     builds under target/interop; build the peers outside the repository \
                     or move that setting",
                    config.display()
                );
            }
        }
    }

    let seconds: u64 = std::env::var("INTEROP_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);

    let cem = build_interop_cem(root)?;
    let mut rows = Vec::new();
    for (index, peer) in PEERS.iter().enumerate() {
        let binary = build_peer(&reference, &work, peer)?;
        let port = 41234 + u16::try_from(index).unwrap_or(0);
        println!("--- {} ({}) ---", peer.name, peer.control_type);
        let outcome = run_against(&cem, &binary, peer, port, seconds);
        match &outcome {
            Ok(log) => println!("{log}"),
            Err(e) => println!("failed: {e:#}"),
        }
        rows.push((peer, outcome));
    }

    println!("\n| Peer | Control type | Expected | Result |\n|---|---|---|---|");
    let mut surprises = Vec::new();
    for (peer, outcome) in &rows {
        let (expected, result) = match (peer.expect, outcome) {
            (Expect::Clean, Ok(_)) => ("clean".to_string(), "✅ clean".to_string()),
            (Expect::Clean, Err(e)) => {
                surprises.push(format!("{} ({}): {e}", peer.name, peer.control_type));
                ("clean".to_string(), format!("❌ {e}"))
            }
            (Expect::PeerDefect(rule), Err(e)) => {
                let text = e.to_string();
                if text.contains(rule) {
                    (
                        format!("peer defect, {rule}"),
                        format!("✅ {rule} as expected"),
                    )
                } else {
                    surprises.push(format!(
                        "{} ({}): expected {rule}, got {text}",
                        peer.name, peer.control_type
                    ));
                    (format!("peer defect, {rule}"), format!("❌ {text}"))
                }
            }
            (Expect::PeerDefect(rule), Ok(_)) => {
                surprises.push(format!(
                    "{} ({}): expected {rule} and the conversation was clean — the peer \
                     may have been fixed upstream, which is good news and a table to update",
                    peer.name, peer.control_type
                ));
                (
                    format!("peer defect, {rule}"),
                    "❌ clean — peer fixed?".to_string(),
                )
            }
        };
        println!(
            "| `{}` | {} | {} | {} |",
            peer.name, peer.s2, expected, result
        );
    }
    if !surprises.is_empty() {
        for surprise in &surprises {
            eprintln!("interop: {surprise}");
        }
        bail!(
            "{} row(s) did not match the recorded matrix",
            surprises.len()
        );
    }
    println!("\nEvery row matched. Peer defects are described in `concepts/INTEROP.md`.");
    Ok(())
}

fn build_interop_cem(root: &Path) -> Result<PathBuf> {
    let status = std::process::Command::new("cargo")
        .current_dir(root)
        .args(["build", "--features", "tokio", "--example", "interop_cem"])
        .status()
        .context("building the interop CEM")?;
    if !status.success() {
        bail!("could not build examples/interop_cem.rs");
    }
    Ok(root.join("target/debug/examples/interop_cem"))
}

/// Copy a peer out of the workspace and build it.
fn build_peer(reference: &Path, work: &Path, peer: &Peer) -> Result<PathBuf> {
    let source = reference.join(peer.path);
    if !source.is_dir() {
        bail!("{} {MISSING_REFERENCE} ({})", peer.path, source.display());
    }
    let target = work.join(peer.bin);
    let binary = target.join("target/release").join(peer.bin);

    build_peer_once(&source, &target, peer)?;
    if binary.is_file() {
        return Ok(binary);
    }

    // A successful build that produced no binary means cargo built something else. The
    // copy is restored from a cache that knows nothing about it, so rather than enumerate
    // the shapes it can come back in, start again from the source once.
    std::fs::remove_dir_all(&target)
        .with_context(|| format!("removing the stale copy at {}", target.display()))?;
    build_peer_once(&source, &target, peer)?;
    if !binary.is_file() {
        bail!(
            "building {} succeeded without producing {}",
            peer.name,
            binary.display()
        );
    }
    Ok(binary)
}

fn build_peer_once(source: &Path, target: &Path, peer: &Peer) -> Result<()> {
    // The manifest is the marker that a copy is there, not the directory. CI caches
    // `target/` wholesale and restores `target/interop/<peer>/target/` — the artifacts it
    // recognises — without the sources beside it, so the directory can exist with nothing
    // in it. `cargo build` in a directory with no manifest walks *up*, finds this
    // workspace, builds s2-kit, reports success in a tenth of a second and leaves no peer
    // binary anywhere. `copy_tree` merges and skips `target/`, so the cached artifacts
    // survive.
    if !target.join("Cargo.toml").is_file() {
        copy_tree(source, target)?;
    }
    // Every time, not only for a fresh copy: the copy is inside *this* workspace, cargo
    // refuses to build a package that believes it belongs to a workspace it is not a
    // member of, and an unpatched manifest is built as this workspace instead. An empty
    // `[workspace]` table is cargo's own documented answer — it makes the copy its own
    // workspace root.
    let manifest = target.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .with_context(|| format!("reading {}", manifest.display()))?;
    if !text.contains("\n[workspace]") {
        std::fs::write(&manifest, format!("{text}\n[workspace]\n"))?;
    }
    let status = std::process::Command::new("cargo")
        .current_dir(target)
        .args(["build", "--release"])
        // A peer's lint hygiene is not this crate's business, and CI exports
        // `RUSTFLAGS: -D warnings` for its own code. Inheriting that into somebody else's
        // source fails the interop job for an unused import — which says nothing about
        // interoperability and cannot be fixed here. `--cap-lints allow` is the same
        // treatment cargo already gives every registry dependency.
        .env("RUSTFLAGS", "--cap-lints allow")
        .status()
        .with_context(|| format!("building {}", peer.name))?;
    if !status.success() {
        bail!("could not build {}", peer.name);
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        // `target/` is the peer's own build output and can be gigabytes.
        if name == "target" {
            continue;
        }
        let (src, dst) = (entry.path(), to.join(&name));
        if entry.file_type()?.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// Start the CEM, point the peer at it, and report what the conversation did.
fn run_against(
    cem: &Path,
    peer_bin: &Path,
    peer: &Peer,
    port: u16,
    seconds: u64,
) -> Result<String> {
    let cem_process = std::process::Command::new(cem)
        .arg(format!("127.0.0.1:{port}"))
        .env("INTEROP_SECONDS", seconds.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("starting the interop CEM")?;

    // The listener is up within a moment; the peer exits immediately if it is not.
    std::thread::sleep(std::time::Duration::from_millis(750));

    let mut rm = std::process::Command::new(peer_bin)
        .env("CEM_URL", format!("ws://127.0.0.1:{port}"))
        .env("CONTROL_TYPE", peer.control_type)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", peer.name))?;

    let cem_output = cem_process.wait_with_output()?;
    let _ = rm.kill();
    let _ = rm.wait();

    let log = String::from_utf8_lossy(&cem_output.stdout).into_owned();
    if cem_output.status.success() {
        Ok(log)
    } else {
        let why = log
            .lines()
            .find(|l| l.starts_with("REFUSED") || l.contains("refused our"))
            .unwrap_or("the conversation did not complete")
            .to_string();
        bail!("{why}")
    }
}
