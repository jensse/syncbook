//! `pushpdf`: put a PDF on the tablet as a document, without ever touching a
//! document that may already carry handwriting.
//!
//! The first push of a name creates the document. Every later push of the
//! same name is a new iteration: it goes into a folder with the same name as
//! the document, next to it, as "<name> <date time>". So the main document
//! (and the ink on it) stays where it is, the library does not fill up with
//! near-identical documents, and every iteration is kept.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

use crate::{scp_up, shq, ssh_output, ssh_run, REMOTE_XOCHITL};

/// One entry of the tablet's library: a document or a folder.
#[derive(Debug, Clone)]
pub struct Entry {
    pub uuid: String,
    pub name: String,
    pub parent: String,
    pub folder: bool,
}

/// Parses the `uuid<TAB>metadata-json` lines [`list`] reads from the tablet,
/// leaving out deleted entries and anything in the trash.
pub fn parse_library(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|line| {
            let (uuid, raw) = line.split_once('\t')?;
            let m: Value = serde_json::from_str(raw).ok()?;
            if m["deleted"] == true || m["parent"] == "trash" {
                return None;
            }
            Some(Entry {
                uuid: uuid.to_string(),
                name: m["visibleName"].as_str()?.to_string(),
                parent: m["parent"].as_str().unwrap_or("").to_string(),
                folder: m["type"] == "CollectionType",
            })
        })
        .collect()
}

fn list(host: &str) -> Result<Vec<Entry>> {
    let cmd = format!(
        "cd {REMOTE_XOCHITL} && for f in *.metadata; do printf '%s\\t' \"${{f%.metadata}}\"; tr -d '\\n' < \"$f\"; echo; done"
    );
    Ok(parse_library(&ssh_output(host, &cmd)?))
}

/// Where a push of `name` goes: `(parent, visible name, folder to create)`.
/// The folder to create is `Some(parent of the folder)` when the iteration
/// folder does not exist yet.
pub fn place(library: &[Entry], name: &str, stamp: &str) -> Result<(Option<String>, String, Option<String>)> {
    let docs: Vec<&Entry> = library.iter().filter(|e| !e.folder && e.name == name).collect();
    match docs.as_slice() {
        [] => Ok((Some(String::new()), name.to_string(), None)),
        [main] => {
            let folder = library
                .iter()
                .find(|e| e.folder && e.name == name && e.parent == main.parent);
            let visible = format!("{name} {stamp}");
            match folder {
                Some(f) => Ok((Some(f.uuid.clone()), visible, None)),
                None => Ok((None, visible, Some(main.parent.clone()))),
            }
        }
        many => bail!(
            "{} documents are named '{name}' ({}); rename all but one on the tablet, or push under another --name",
            many.len(),
            many.iter().map(|e| &e.uuid[..8]).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Where a document goes with `--folder`: the top-level folder of that name
/// (`None` = create it), and its visible name (with the stamp only when the
/// folder already holds a document of that name).
pub fn place_in_folder(library: &[Entry], folder: &str, name: &str, stamp: &str) -> Result<(Option<String>, String)> {
    let folders: Vec<&Entry> = library.iter().filter(|e| e.folder && e.name == folder && e.parent.is_empty()).collect();
    let id = match folders.as_slice() {
        [] => None,
        [f] => Some(f.uuid.clone()),
        many => bail!(
            "{} top-level folders are named '{folder}' ({}); rename all but one on the tablet",
            many.len(),
            many.iter().map(|e| &e.uuid[..8]).collect::<Vec<_>>().join(", ")
        ),
    };
    let taken = id
        .as_ref()
        .is_some_and(|f| library.iter().any(|e| !e.folder && e.parent == *f && e.name == name));
    let visible = if taken { format!("{name} {stamp}") } else { name.to_string() };
    Ok((id, visible))
}

fn metadata(name: &str, parent: &str, kind: &str, now_ms: &str) -> Value {
    if kind == "CollectionType" {
        return json!({
            "createdTime": now_ms, "lastModified": now_ms, "parent": parent,
            "pinned": false, "type": kind, "visibleName": name,
        });
    }
    json!({
        "createdTime": now_ms, "deleted": false, "lastModified": now_ms, "lastOpened": "",
        "lastOpenedPage": 0, "metadatamodified": false, "modified": false, "new": false,
        "parent": parent, "pinned": false, "source": "", "synced": false,
        "type": kind, "version": 0, "visibleName": name,
    })
}

/// Uploads `file` as a new document, per [`place`]. With `restart`, restarts
/// xochitl so the tablet shows it at once.
pub fn pushpdf(host: &str, file: &Path, name: Option<&str>, folder: Option<&str>, restart: bool) -> Result<()> {
    if file
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
        != Some("pdf")
    {
        bail!("{} is not a .pdf file", file.display());
    }
    let name = match name {
        Some(n) => n.to_string(),
        None => file
            .file_stem()
            .ok_or_else(|| anyhow!("no file name"))?
            .to_string_lossy()
            .into_owned(),
    };
    let stamp = crate::local_stamp();
    let library = list(host)?;
    let (parent, visible, new_folder, folder_name) = match folder {
        Some(f) => {
            let (id, visible) = place_in_folder(&library, f, &name, &stamp)?;
            match id {
                Some(id) => (Some(id), visible, None, f.to_string()),
                None => (None, visible, Some(String::new()), f.to_string()),
            }
        }
        None => {
            let (p, v, n) = place(&library, &name, &stamp)?;
            (p, v, n, name.clone())
        }
    };

    // New ids and the time come from the tablet, so the push needs nothing
    // platform-specific here.
    let ids = ssh_output(
        host,
        "cat /proc/sys/kernel/random/uuid; cat /proc/sys/kernel/random/uuid; date +%s000",
    )?;
    let mut it = ids.lines().map(str::trim);
    let (doc_id, folder_id, now_ms) = match (it.next(), it.next(), it.next()) {
        (Some(a), Some(b), Some(c)) => (a.to_string(), b.to_string(), c.to_string()),
        _ => bail!("could not get new ids from the tablet"),
    };

    let tmp = std::env::temp_dir().join(format!("syncbook-push-{doc_id}"));
    fs::create_dir_all(&tmp)?;
    let up = |local: &Path, remote: String| -> Result<()> {
        scp_up(host, local, &format!("{remote}.new"))?;
        ssh_run(host, &format!("mv {} {}", shq(&format!("{remote}.new")), shq(&remote)))
    };

    let parent = match (parent, new_folder) {
        (Some(p), _) => p,
        (None, Some(folder_parent)) => {
            let meta = tmp.join("folder.metadata");
            fs::write(
                &meta,
                serde_json::to_string_pretty(&metadata(&folder_name, &folder_parent, "CollectionType", &now_ms))?,
            )?;
            up(&meta, format!("{REMOTE_XOCHITL}/{folder_id}.metadata"))?;
            println!("Created folder '{folder_name}' ({folder_id})");
            folder_id
        }
        (None, None) => unreachable!("place() gives a parent or a folder to create"),
    };

    // The PDF and .content first, .metadata last: until the metadata is there
    // the tablet does not list the document, so it never sees half of one.
    let content = tmp.join("doc.content");
    fs::write(&content, serde_json::to_string_pretty(&json!({"fileType": "pdf"}))?)?;
    up(file, format!("{REMOTE_XOCHITL}/{doc_id}.pdf"))?;
    up(&content, format!("{REMOTE_XOCHITL}/{doc_id}.content"))?;
    let meta = tmp.join("doc.metadata");
    fs::write(
        &meta,
        serde_json::to_string_pretty(&metadata(&visible, &parent, "DocumentType", &now_ms))?,
    )?;
    up(&meta, format!("{REMOTE_XOCHITL}/{doc_id}.metadata"))?;
    fs::remove_dir_all(&tmp).ok();

    let check = ssh_output(
        host,
        &format!("cd {REMOTE_XOCHITL} && ls {doc_id}.pdf {doc_id}.content {doc_id}.metadata | wc -l"),
    )?;
    if check.trim() != "3" {
        bail!("the document's files are not all on the tablet ({doc_id}); check {REMOTE_XOCHITL}");
    }
    let place_text = if parent.is_empty() {
        "the top level".to_string()
    } else {
        format!("the folder '{folder_name}'")
    };
    println!("Pushed '{visible}' ({doc_id}) to {place_text}.");
    if restart {
        ssh_run(host, "systemctl restart xochitl").context("restarting xochitl")?;
        println!("Restarted xochitl; the document shows in the library now.");
    } else {
        println!("The tablet lists it after xochitl restarts: run again with --restart, or restart the tablet.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_option_finds_creates_and_stamps() {
        let l = lib();
        // An existing top-level folder is used; a free name keeps no stamp.
        assert_eq!(place_in_folder(&l, "Work", "New", "S").unwrap(), (Some("dddddddd-0000".into()), "New".into()));
        // A name already in that folder gets the stamp.
        assert_eq!(place_in_folder(&l, "Work", "Sketch", "S").unwrap(), (Some("dddddddd-0000".into()), "Sketch S".into()));
        // A document with the folder's name is not a folder: create one.
        assert_eq!(place_in_folder(&l, "Plan", "X", "S").unwrap(), (None, "X".into()));
        // A nested folder of that name is not the top-level one.
        assert_eq!(place_in_folder(&l, "Sketch", "X", "S").unwrap(), (None, "X".into()));
    }

    fn lib() -> Vec<Entry> {
        parse_library(concat!(
            "aaaaaaaa-0000\t{\"visibleName\": \"Plan\", \"parent\": \"\", \"type\": \"DocumentType\", \"deleted\": false}\n",
            "bbbbbbbb-0000\t{\"visibleName\": \"Old\", \"parent\": \"trash\", \"type\": \"DocumentType\"}\n",
            "cccccccc-0000\t{\"visibleName\": \"Sketch\", \"parent\": \"dddddddd-0000\", \"type\": \"DocumentType\"}\n",
            "dddddddd-0000\t{\"visibleName\": \"Work\", \"parent\": \"\", \"type\": \"CollectionType\"}\n",
            "eeeeeeee-0000\t{\"visibleName\": \"Sketch\", \"parent\": \"dddddddd-0000\", \"type\": \"CollectionType\"}\n",
            "not json at all\n",
        ))
    }

    #[test]
    fn reads_the_library_without_the_trash() {
        let l = lib();
        assert_eq!(l.len(), 4);
        assert!(l.iter().all(|e| e.name != "Old"));
    }

    #[test]
    fn a_new_name_becomes_a_document_at_the_top() {
        assert_eq!(
            place(&lib(), "New", "2026-11-28 12.00").unwrap(),
            (Some(String::new()), "New".into(), None)
        );
    }

    #[test]
    fn a_second_push_goes_into_a_new_folder_beside_the_main_document() {
        assert_eq!(
            place(&lib(), "Plan", "2026-11-28 12.00").unwrap(),
            (None, "Plan 2026-11-28 12.00".into(), Some(String::new()))
        );
    }

    #[test]
    fn later_pushes_go_into_the_existing_folder_and_never_replace_the_main_document() {
        assert_eq!(
            place(&lib(), "Sketch", "2026-11-28 12.00").unwrap(),
            (Some("eeeeeeee-0000".into()), "Sketch 2026-11-28 12.00".into(), None)
        );
    }

    #[test]
    fn two_documents_with_the_same_name_stop_the_push() {
        let mut l = lib();
        l.push(Entry {
            uuid: "ffffffff-0000".into(),
            name: "Plan".into(),
            parent: "".into(),
            folder: false,
        });
        assert!(place(&l, "Plan", "x")
            .unwrap_err()
            .to_string()
            .contains("2 documents are named 'Plan'"));
    }
}
