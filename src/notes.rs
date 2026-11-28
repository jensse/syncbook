//! Reading handwritten notes on a PDF: the ink drawn thin over the page it
//! was written on, one cropped image per note, and the nearest text on the
//! page as each note's anchor (`pullrm --overlay` and `pullrm --notes`).
//!
//! Why: rendering ink on its own loses what each note is *about*, and the
//! pen's pressure-based width drowns letters written small or zoomed out.
//! Drawing the ink thin, in red, over the page fixes both; cutting one image
//! per cluster of ink means a reader (person or model) looks at a few small
//! images instead of one big page; and the nearest line of PDF text tells
//! which box or paragraph a note sits next to without looking at all.
//!
//! Geometry: `rmc` writes SVG in points (72/226 of a screen pixel), with x
//! centred on the page's middle and y from the page top. A PDF page is fitted
//! to the 1404x1872 screen (best fit, centred horizontally, top-aligned).

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// SVG units (points) per reMarkable screen pixel, as `rmc` uses.
const SCALE: f64 = 72.0 / 226.0;
/// The screen, in SVG units.
const SCREEN_W: f64 = 1404.0 * SCALE;
const SCREEN_H: f64 = 1872.0 * SCALE;
/// Strokes closer than this (SVG units) belong to the same note.
const GAP: f64 = 8.0;
/// Space kept around a note in its crop, so its surroundings show.
const MARGIN: f64 = 14.0;

/// An axis-aligned box in SVG units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    fn union(self, o: Rect) -> Rect {
        Rect {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }
    fn grow(self, d: f64) -> Rect {
        Rect {
            x0: self.x0 - d,
            y0: self.y0 - d,
            x1: self.x1 + d,
            y1: self.y1 + d,
        }
    }
    fn touches(self, o: Rect) -> bool {
        self.x0 <= o.x1 && o.x0 <= self.x1 && self.y0 <= o.y1 && o.y0 <= self.y1
    }
    /// Shortest distance between two boxes; 0 when they overlap.
    fn distance(self, o: Rect) -> f64 {
        let dx = (o.x0 - self.x1).max(self.x0 - o.x1).max(0.0);
        let dy = (o.y0 - self.y1).max(self.y0 - o.y1).max(0.0);
        (dx * dx + dy * dy).sqrt()
    }
    fn w(self) -> f64 {
        self.x1 - self.x0
    }
    fn h(self) -> f64 {
        self.y1 - self.y0
    }
}

/// What `rmc` drew on one page: the bounding box of every polyline, the
/// SVG body to draw again, and any typed text.
pub struct Ink {
    pub strokes: Vec<Rect>,
    pub body: String,
    pub typed: Vec<String>,
}

/// Reads the SVG `rmc` wrote for one page.
pub fn read_ink(svg: &str) -> Result<Ink> {
    let start = svg.find("<g id=\"p1\"").context("rmc SVG without its page group")?;
    let end = svg.rfind("</svg>").context("rmc SVG without an end")?;
    let body = svg[start..end].to_string();
    if body.contains("transform=\"translate(")
        && body
            .split("transform=\"translate(")
            .skip(1)
            .any(|t| !t.starts_with("0.0, 0.0)"))
    {
        // Every page seen so far has only zero offsets; a moved layer would
        // put the note boxes in the wrong place, so say so rather than guess.
        eprintln!("  warning: this page has a moved layer; note positions may be off");
    }
    let mut strokes = Vec::new();
    for part in body.split("<polyline").skip(1) {
        if let Some(r) = attr(part, "points").and_then(|p| bbox_of_points(&p)) {
            strokes.push(r);
        }
    }
    let mut typed = Vec::new();
    for part in body.split("<text").skip(1) {
        if let (Some(gt), Some(end)) = (part.find('>'), part.find("</text>")) {
            let t = unescape(part[gt + 1..end].trim());
            if !t.is_empty() {
                typed.push(t);
            }
        }
    }
    Ok(Ink { strokes, body, typed })
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let i = tag.find(&key)? + key.len();
    let j = tag[i..].find('"')? + i;
    Some(tag[i..j].to_string())
}

fn bbox_of_points(points: &str) -> Option<Rect> {
    let mut r: Option<Rect> = None;
    for pair in points.split_whitespace() {
        let (x, y) = pair.split_once(',')?;
        let (x, y) = (x.parse::<f64>().ok()?, y.parse::<f64>().ok()?);
        let p = Rect {
            x0: x,
            y0: y,
            x1: x,
            y1: y,
        };
        r = Some(r.map_or(p, |r| r.union(p)));
    }
    r
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Standard base64 (RFC 4648, with padding), for embedding the page image.
fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for k in 0..4 {
            if k <= c.len() {
                out.push(T[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Groups strokes into notes, in two passes. First strokes closer than
/// [`GAP`] become words; then words closer than one line of the writing
/// (the median word height, so it follows how big the person wrote)
/// become notes. Returns one box per note with its stroke count, in reading
/// order (top to bottom by bands, then left to right).
pub fn cluster(strokes: &[Rect]) -> Vec<(Rect, usize)> {
    let words = join(&strokes.iter().map(|r| (*r, 1)).collect::<Vec<_>>(), GAP);
    let mut heights: Vec<f64> = words.iter().filter(|w| w.1 >= 3).map(|w| w.0.h()).collect();
    heights.sort_by(f64::total_cmp);
    let line = heights
        .get(heights.len() / 2)
        .copied()
        .unwrap_or(GAP)
        .clamp(GAP, 5.0 * GAP);
    let mut notes = join(&words, line);
    notes.sort_by(|a, b| {
        (a.0.y0 / 40.0)
            .floor()
            .total_cmp(&(b.0.y0 / 40.0).floor())
            .then(a.0.x0.total_cmp(&b.0.x0))
    });
    notes
}

/// Joins boxes closer than `gap` (union-find over a sweep by x).
fn join(items: &[(Rect, usize)], gap: f64) -> Vec<(Rect, usize)> {
    let n = items.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| items[a].0.x0.total_cmp(&items[b].0.x0));
    for (k, &i) in order.iter().enumerate() {
        let gi = items[i].0.grow(gap / 2.0);
        for &j in &order[k + 1..] {
            if items[j].0.x0 - gap / 2.0 > gi.x1 {
                break;
            }
            if gi.touches(items[j].0.grow(gap / 2.0)) {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                if a != b {
                    parent[a] = b;
                }
            }
        }
    }
    let mut groups: std::collections::BTreeMap<usize, (Rect, usize)> = Default::default();
    for (i, item) in items.iter().enumerate() {
        let root = find(&mut parent, i);
        groups
            .entry(root)
            .and_modify(|(r, c)| {
                *r = r.union(item.0);
                *c += item.1
            })
            .or_insert(*item);
    }
    groups.into_values().collect()
}

/// One line of text on the PDF page, in SVG units.
pub struct TextLine {
    pub rect: Rect,
    pub text: String,
}

/// Where the PDF page sits on the screen, in SVG units.
pub fn page_rect(pdf_w: f64, pdf_h: f64) -> Rect {
    let k = (SCREEN_W / pdf_w).min(SCREEN_H / pdf_h);
    let (w, h) = (pdf_w * k, pdf_h * k);
    Rect {
        x0: -w / 2.0,
        y0: 0.0,
        x1: w / 2.0,
        y1: h,
    }
}

/// The page size and text lines of one PDF page, from `pdftotext -bbox-layout`
/// output, placed on the screen.
pub fn read_layout(xhtml: &str) -> Result<(Rect, Vec<TextLine>)> {
    let page = xhtml
        .split("<page ")
        .nth(1)
        .context("pdftotext output without a page")?;
    let num = |s: &str, k: &str| attr(s, k).and_then(|v| v.parse::<f64>().ok());
    let (pw, ph) = match (num(page, "width"), num(page, "height")) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => (w, h),
        _ => bail!("pdftotext output without a page size"),
    };
    let place = page_rect(pw, ph);
    let k = place.w() / pw;
    let mut lines = Vec::new();
    for part in page.split("<line ").skip(1) {
        let head = &part[..part.find('>').unwrap_or(0)];
        let (Some(x0), Some(y0), Some(x1), Some(y1)) = (
            num(head, "xMin"),
            num(head, "yMin"),
            num(head, "xMax"),
            num(head, "yMax"),
        ) else {
            continue;
        };
        let body = &part[..part.find("</line>").unwrap_or(part.len())];
        let words: Vec<String> = body
            .split("<word ")
            .skip(1)
            .filter_map(|w| Some(unescape(w[w.find('>')? + 1..w.find("</word>")?].trim())))
            .collect();
        if words.is_empty() {
            continue;
        }
        lines.push(TextLine {
            rect: Rect {
                x0: place.x0 + x0 * k,
                y0: place.y0 + y0 * k,
                x1: place.x0 + x1 * k,
                y1: place.y0 + y1 * k,
            },
            text: words.join(" "),
        });
    }
    Ok((place, lines))
}

/// The page line closest to a note, with its distance in SVG units.
pub fn nearest(note: Rect, lines: &[TextLine]) -> Option<(&TextLine, f64)> {
    lines
        .iter()
        .map(|l| (l, note.distance(l.rect)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
}

/// The ink body with black ink drawn red and every pen stroke at `width`.
/// Width follows pen pressure, so a wide stroke is not a highlighter: in
/// `rmc` the highlighter and shader are the strokes drawn with opacity under
/// 1, and they keep their own colour and width, as does white (eraser) ink.
pub fn restyle(body: &str, width: f64) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(i) = rest.find("style=\"") {
        let (head, tail) = rest.split_at(i + "style=\"".len());
        out.push_str(head);
        let end = tail.find('"').unwrap_or(tail.len());
        let style = &tail[..end];
        let see_through = style.split(';').any(|d| {
            d.trim()
                .strip_prefix("opacity:")
                .and_then(|v| v.trim().parse::<f64>().ok())
                .is_some_and(|o| o < 1.0)
        });
        if style.contains("stroke-width:") && !see_through && !style.contains("rgb(255, 255, 255)") {
            let decls: Vec<String> = style
                .split(';')
                .map(|d| match d.trim() {
                    t if t.starts_with("stroke-width:") => format!(" stroke-width:{width:.3}"),
                    "stroke:rgb(0, 0, 0)" => " stroke:rgb(200, 0, 0)".to_string(),
                    _ => d.to_string(),
                })
                .collect();
            out.push_str(&decls.join(";"));
        } else {
            out.push_str(style);
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// An SVG of `view` with the page image (if any) faded behind the ink.
pub fn compose(view: Rect, background: Option<(&str, Rect)>, ink: &str) -> String {
    let mut s = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" viewBox=\"{:.3} {:.3} {:.3} {:.3}\">\n<rect x=\"{:.3}\" y=\"{:.3}\" width=\"{:.3}\" height=\"{:.3}\" fill=\"white\"/>\n",
        view.x0, view.y0, view.w(), view.h(), view.x0, view.y0, view.w(), view.h()
    );
    if let Some((href, r)) = background {
        s.push_str(&format!(
            "<image x=\"{:.3}\" y=\"{:.3}\" width=\"{:.3}\" height=\"{:.3}\" opacity=\"0.6\" preserveAspectRatio=\"none\" xlink:href=\"{}\"/>\n",
            r.x0, r.y0, r.w(), r.h(), escape(href)
        ));
    }
    s.push_str(ink);
    s.push_str("\n</svg>\n");
    s
}

/// Renders SVG files to PNG at the given pixel widths, in one `cairosvg` run.
pub fn render_pngs(jobs: &[(PathBuf, PathBuf, u32)]) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = jobs
        .iter()
        .map(|(svg, png, w)| format!("({:?},{:?},{w})", svg.display().to_string(), png.display().to_string()))
        .collect();
    let py = format!(
        "import cairosvg\nfor s, p, w in [{}]:\n    cairosvg.svg2png(url=s, write_to=p, output_width=w)",
        list.join(",")
    );
    let status = Command::new("uv")
        .args(["run", "-q", "--with", "cairosvg", "python3", "-c"])
        .arg(&py)
        .status()
        .context("running `uv run cairosvg`")?;
    if !status.success() {
        bail!("PNG render of the notes failed");
    }
    Ok(())
}

/// Rasterises one PDF page with `pdftoppm` (poppler) and reads its layout
/// with `pdftotext -bbox-layout`. `page` is 0-based.
pub fn pdf_page(pdf: &Path, page: usize, out_dir: &Path) -> Result<(PathBuf, Rect, Vec<TextLine>)> {
    let n = (page + 1).to_string();
    let prefix = out_dir.join(format!("pdf-page-{n}"));
    let status = Command::new("pdftoppm")
        .args(["-f", &n, "-l", &n, "-r", "110", "-png", "-singlefile"])
        .arg(pdf)
        .arg(&prefix)
        .status()
        .context("running `pdftoppm` -- is poppler installed? see README prerequisites")?;
    if !status.success() {
        bail!("pdftoppm failed for page {n}");
    }
    let out = Command::new("pdftotext")
        .args(["-bbox-layout", "-f", &n, "-l", &n])
        .arg(pdf)
        .arg("-")
        .output()
        .context("running `pdftotext`")?;
    if !out.status.success() {
        bail!("pdftotext failed for page {n}");
    }
    let (rect, lines) = read_layout(&String::from_utf8_lossy(&out.stdout))?;
    Ok((prefix.with_extension("png"), rect, lines))
}

/// One page's notes, ready to write out.
pub struct PageNotes {
    pub page: usize,
    pub page_id: String,
    pub overview: Option<String>,
    pub notes: Vec<serde_json::Value>,
    pub typed: Vec<String>,
}

/// Draws one page's overview (`overlay`) and, when `crops` is set, one image
/// per note with its nearest page text.
pub fn page_notes(
    out_dir: &Path,
    page: usize,
    page_id: &str,
    rm_svg: &Path,
    pdf: Option<(&Path, usize)>,
    crops: bool,
) -> Result<PageNotes> {
    let ink = read_ink(&fs::read_to_string(rm_svg)?)?;
    let (background, lines) = match pdf {
        Some((pdf, pdf_page_no)) => {
            let (png, rect, lines) = pdf_page(pdf, pdf_page_no, out_dir)?;
            // Embedded as a data URL: cairosvg loads no other image without
            // `unsafe`, and the page would silently go missing.
            let href = format!("data:image/png;base64,{}", base64(&fs::read(&png)?));
            (Some((href, rect)), lines)
        }
        None => (None, Vec::new()),
    };
    let screen = Rect {
        x0: -SCREEN_W / 2.0,
        y0: 0.0,
        x1: SCREEN_W / 2.0,
        y1: SCREEN_H,
    };
    let page_box = background.as_ref().map_or(screen, |b| b.1);
    let notes = cluster(&ink.strokes);
    let all = notes.iter().fold(page_box, |acc, n| acc.union(n.0)).grow(MARGIN);
    let bg = background.as_ref().map(|(h, r)| (h.as_str(), *r));

    let stem = format!("page-{:02}", page + 1);
    let mut jobs = Vec::new();
    let overview_svg = out_dir.join(format!("{stem}-overlay.svg"));
    let overview_png = overview_svg.with_extension("png");
    fs::write(
        &overview_svg,
        compose(all, bg, &restyle(&ink.body, (all.w() / 1600.0 * 1.4).max(0.3))),
    )?;
    jobs.push((overview_svg, overview_png.clone(), 1600));

    let mut out = Vec::new();
    if crops {
        let thin = restyle(&ink.body, 0.32);
        for (k, (r, count)) in notes.iter().enumerate() {
            let view = r.grow(MARGIN);
            let svg = out_dir.join(format!("{stem}-note-{:02}.svg", k + 1));
            let png = svg.with_extension("png");
            let width = ((view.w() * 5.0).round() as u32).clamp(400, 1400);
            fs::write(&svg, compose(view, bg, &thin))?;
            jobs.push((svg, png.clone(), width));
            let near = nearest(*r, &lines)
                .map(|(l, d)| serde_json::json!({"text": l.text, "distance": (d * 10.0).round() / 10.0}));
            out.push(serde_json::json!({
                "note": k + 1,
                "image": png.file_name().unwrap().to_string_lossy(),
                "box": [r.x0.round(), r.y0.round(), r.w().round(), r.h().round()],
                "on_page": r.touches(page_box),
                "strokes": count,
                "near": near,
            }));
        }
    }
    render_pngs(&jobs)?;
    Ok(PageNotes {
        page: page + 1,
        page_id: page_id.to_string(),
        overview: Some(overview_png.file_name().unwrap().to_string_lossy().into_owned()),
        notes: out,
        typed: ink.typed,
    })
}

/// Writes `notes.json` and a readable `notes.md` for the pages pulled.
pub fn write_index(out_dir: &Path, name: &str, uuid: &str, pages: &[PageNotes]) -> Result<()> {
    let json = serde_json::json!({
        "document": name,
        "uuid": uuid,
        "pages": pages.iter().map(|p| serde_json::json!({
            "page": p.page, "page_id": p.page_id, "overview": p.overview, "notes": p.notes, "typed_text": p.typed,
        })).collect::<Vec<_>>(),
    });
    fs::write(out_dir.join("notes.json"), serde_json::to_string_pretty(&json)?)?;
    let mut md = format!("# Notes on {name}\n\nOne image per note, the ink in red over the page. \"Near\" is the closest line of the page's text.\n");
    for p in pages {
        md.push_str(&format!("\n## Page {}\n\n", p.page));
        if let Some(o) = &p.overview {
            md.push_str(&format!("Whole page: ![page {}]({o})\n\n", p.page));
        }
        for n in &p.notes {
            let near = n["near"]["text"]
                .as_str()
                .map(|t| format!("near \"{t}\""))
                .unwrap_or_else(|| "no page text".into());
            let off = if n["on_page"] == false {
                ", outside the page"
            } else {
                ""
            };
            md.push_str(&format!(
                "- Note {}: {near}{off}\n\n  ![note {}]({})\n",
                n["note"],
                n["note"],
                n["image"].as_str().unwrap_or("")
            ));
        }
        for t in &p.typed {
            md.push_str(&format!("- Typed: {t}\n"));
        }
    }
    fs::write(out_dir.join("notes.md"), md)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x0: f64, y0: f64, x1: f64, y1: f64) -> Rect {
        Rect { x0, y0, x1, y1 }
    }

    #[test]
    fn strokes_close_together_are_one_note_and_far_apart_are_two() {
        let strokes = [
            r(0.0, 0.0, 10.0, 5.0),
            r(12.0, 0.0, 20.0, 5.0),
            r(100.0, 0.0, 110.0, 5.0),
        ];
        let notes = cluster(&strokes);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0], (r(0.0, 0.0, 20.0, 5.0), 2));
        assert_eq!(notes[1].1, 1);
    }

    #[test]
    fn lines_of_one_note_join_but_two_notes_a_few_lines_apart_stay_apart() {
        // Two notes of three lines each, written 12 high with 6 between lines,
        // 60 apart: the line gap is wider than GAP, but under a line height.
        let mut strokes = Vec::new();
        for top in [0.0, 120.0] {
            for line in 0..3 {
                let y = top + line as f64 * 18.0;
                for word in 0..3 {
                    let x = word as f64 * 30.0;
                    for s in 0..4 {
                        strokes.push(r(x + s as f64 * 5.0, y, x + s as f64 * 5.0 + 4.0, y + 12.0));
                    }
                }
            }
        }
        let notes = cluster(&strokes);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(notes[0].1, 36);
    }

    #[test]
    fn base64_matches_the_rfc_vectors() {
        for (plain, coded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
    }

    #[test]
    fn notes_come_in_reading_order() {
        let notes = cluster(&[
            r(200.0, 300.0, 210.0, 305.0),
            r(0.0, 0.0, 5.0, 5.0),
            r(200.0, 0.0, 205.0, 5.0),
        ]);
        let firsts: Vec<f64> = notes.iter().map(|n| n.0.x0 + n.0.y0).collect();
        assert_eq!(firsts, vec![0.0, 200.0, 500.0]);
    }

    #[test]
    fn reads_polylines_and_typed_text_from_rmc_svg() {
        let svg = r#"<svg><g id="p1" style="display:inline"><g id="CrdtId(0, 1)" transform="translate(0.0, 0.0)">
<polyline style="fill:none; stroke:rgb(0, 0, 0); stroke-width:0.502; opacity:1" stroke-linecap="round" points="1.0,2.0 3.0,-4.0 "/>
<text x="5" y="6" class="plain">Ja &amp; nei</text></g></g></svg>"#;
        let ink = read_ink(svg).unwrap();
        assert_eq!(ink.strokes, vec![r(1.0, -4.0, 3.0, 2.0)]);
        assert_eq!(ink.typed, vec!["Ja & nei".to_string()]);
    }

    #[test]
    fn pen_strokes_go_thin_and_red_however_hard_pressed_but_highlighter_keeps_its_look() {
        let pen = r#"style="fill:none; stroke:rgb(0, 0, 0); stroke-width:12.434; opacity:1""#;
        let light = r#"style="fill:none; stroke:rgb(0, 0, 0); stroke-width:0.502; opacity:1""#;
        let marker = r#"style="fill:none; stroke:rgb(255, 237, 117); stroke-width:15.0; opacity:0.3""#;
        let eraser = r#"style="fill:none; stroke:rgb(255, 255, 255); stroke-width:9.0; opacity:1""#;
        assert_eq!(
            restyle(pen, 0.32),
            r#"style="fill:none; stroke:rgb(200, 0, 0); stroke-width:0.320; opacity:1""#
        );
        assert_eq!(
            restyle(light, 0.32),
            r#"style="fill:none; stroke:rgb(200, 0, 0); stroke-width:0.320; opacity:1""#
        );
        assert_eq!(restyle(marker, 0.32), marker);
        assert_eq!(restyle(eraser, 0.32), eraser);
        assert_eq!(
            restyle(r#"<g style="display:inline">"#, 0.32),
            r#"<g style="display:inline">"#
        );
    }

    #[test]
    fn a_pdf_page_is_fitted_to_the_screen_and_its_lines_placed_on_it() {
        let xhtml = r#"<page width="750.000000" height="1005.120000"><flow><block><line xMin="75" yMin="100" xMax="375" yMax="110"><word xMin="75" yMin="100" xMax="200" yMax="110">Sett</word><word xMin="210" yMin="100" xMax="375" yMax="110">og telt</word></line></block></flow></page>"#;
        let (page, lines) = read_layout(xhtml).unwrap();
        assert!(
            (page.h() - SCREEN_H).abs() < 0.01,
            "height-limited page fills the screen height"
        );
        assert!((page.x0 + page.x1).abs() < 1e-9, "centred");
        assert_eq!(lines[0].text, "Sett og telt");
        let k = page.w() / 750.0;
        assert!((lines[0].rect.x0 - (page.x0 + 75.0 * k)).abs() < 1e-9);
        let (l, d) = nearest(
            r(
                lines[0].rect.x0,
                lines[0].rect.y1 + 3.0,
                lines[0].rect.x0 + 5.0,
                lines[0].rect.y1 + 8.0,
            ),
            &lines,
        )
        .unwrap();
        assert_eq!(l.text, "Sett og telt");
        assert!((d - 3.0).abs() < 1e-9);
    }
}
