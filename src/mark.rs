//! `mark`: a read receipt in ink. Adds a small check mark, on its own layer
//! ("syncbook read"), in the bottom-right corner of a page, so the person who
//! wrote on it sees, on the tablet, that the page has been read.
//!
//! Rules (operator, 2026-11-28, on the tablet: "Only on pages you have
//! created or are given explicit access to"):
//! - only pages with a PDF page behind them (pages that came with the
//!   document); a page added on the tablet is the writer's own and is refused;
//! - a page that already has the mark is left alone;
//! - the write goes through [`crate::pushrm`]: backup first, upload to a temp
//!   file and rename, hash-checked after.
//!
//! The layer is built with `rmscene` (through `uv`, like the renderers), the
//! same way as `examples/annotate.py`: a new author id and a layer registered
//! with `left_id = right_id = (0, 0)`, never linked to existing items.

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::{fetch_content, find_notebook_uuid, page_list, scp_down, ssh_output, REMOTE_XOCHITL};

/// The layer's name; also how an existing mark is recognised.
pub const LAYER: &str = "syncbook read";

/// Adds the mark layer to `src`, writing `dst`. Prints `already` and writes
/// nothing when the page has the layer.
const PY: &str = r#"
import io, sys, uuid
from rmscene import scene_items as si
from rmscene import scene_stream as ss
src, dst, name = sys.argv[1], sys.argv[2], sys.argv[3]
blocks = list(ss.read_blocks(open(src, "rb")))
for b in blocks:
    g = getattr(b, "group", None)
    if g is not None and getattr(g.label, "value", None) == name:
        print("already"); sys.exit(0)
authors = next(b for b in blocks if isinstance(b, ss.AuthorIdsBlock))
a = max(authors.author_uuids.keys()) + 1
ids = dict(authors.author_uuids); ids[a] = uuid.uuid4()
layer = ss.CrdtId(a, 1)
def pt(x, y):
    return si.Point(x=x, y=y, speed=0, direction=0, width=10, pressure=180)
# A check mark in the bottom-right corner, in page units (x from -702 to 702,
# y from 0 to 1872 on the screen).
tick = [pt(560, 1770), pt(585, 1800), pt(640, 1725)]
blocks = [ss.AuthorIdsBlock(author_uuids=ids) if isinstance(b, ss.AuthorIdsBlock) else b for b in blocks]
blocks += [
    ss.SceneTreeBlock(extra_data=b"", tree_id=layer, node_id=ss.CrdtId(0, 0), is_update=True, parent_id=ss.CrdtId(0, 1)),
    ss.TreeNodeBlock(extra_data=b"", group=si.Group(node_id=layer, children=si.CrdtSequence(),
        label=si.LwwValue(timestamp=ss.CrdtId(a, 2), value=name), visible=si.LwwValue(timestamp=ss.CrdtId(0, 0), value=True))),
    ss.SceneGroupItemBlock(extra_data=b"", parent_id=ss.CrdtId(0, 1), item=ss.CrdtSequenceItem(
        item_id=ss.CrdtId(a, 3), left_id=ss.CrdtId(0, 0), right_id=ss.CrdtId(0, 0), deleted_length=0, value=layer), extra_value_data=b""),
    ss.SceneLineItemBlock(extra_data=b"", parent_id=layer, item=ss.CrdtSequenceItem(
        item_id=ss.CrdtId(a, 4), left_id=ss.CrdtId(0, 0), right_id=ss.CrdtId(0, 0), deleted_length=0,
        value=si.Line(color=si.PenColor.BLACK, tool=si.Pen.FINELINER_2, points=tick, thickness_scale=2.0,
                      starting_length=0.0, move_id=None, color_rgba=None)), extra_value_data=b""),
]
buf = io.BytesIO(); ss.write_blocks(buf, blocks)
open(dst, "wb").write(buf.getvalue())
print("marked")
"#;

/// Marks each of `pages` (1-based) in `notebook` as read.
pub fn mark(host: &str, notebook: &str, pages: &[usize]) -> Result<()> {
    let uuid = find_notebook_uuid(host, notebook)?;
    let list = page_list(&fetch_content(host, &uuid)?)?;
    let tmp = std::env::temp_dir().join(format!("syncbook-mark-{uuid}"));
    fs::create_dir_all(&tmp)?;
    for &n in pages {
        let Some((page_id, pdf_page)) = n.checked_sub(1).and_then(|i| list.get(i)) else {
            bail!("page {n} does not exist (the document has {} pages)", list.len());
        };
        if pdf_page.is_none() {
            println!("  page {n}: not marked -- it was added on the tablet, so it is the writer's own page");
            continue;
        }
        let remote = format!("{REMOTE_XOCHITL}/{uuid}/{page_id}.rm");
        if ssh_output(host, &format!("test -e {remote} && echo yes")).unwrap_or_default().trim() != "yes" {
            println!("  page {n}: not marked -- nothing written on it yet");
            continue;
        }
        let src = tmp.join(format!("{page_id}.rm"));
        let dst = tmp.join(format!("{page_id}.marked.rm"));
        scp_down(host, &remote, &src)?;
        let out = Command::new("uv")
            .args(["run", "-q", "--with", "rmscene", "python3", "-I", "-c", PY])
            .arg(&src)
            .arg(&dst)
            .arg(LAYER)
            .output()
            .context("running `uv run rmscene`")?;
        let said = String::from_utf8_lossy(&out.stdout);
        if !out.status.success() {
            bail!("adding the mark to page {n} failed: {}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or(""));
        }
        if said.trim() == "already" {
            println!("  page {n}: already marked");
            continue;
        }
        println!("  page {n}: marking");
        crate::pushrm(host, &uuid, page_id, Path::new(&dst))?;
    }
    fs::remove_dir_all(&tmp).ok();
    Ok(())
}
