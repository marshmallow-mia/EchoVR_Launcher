//! Adds permissions and features to an app's compiled `AndroidManifest.xml`.
//!
//! The file is a row of chunks (AOSP's `ResourceTypes.h`): the string pool first, then the
//! resource ids of the attribute names that open the pool, then the elements. New strings
//! are appended to the pool, so every index already in the file still means the same, and
//! the new elements go in front of `<application>`.

use anyhow::{bail, ensure, Context, Result};

const CHUNK_XML: u16 = 0x0003;
const CHUNK_STRINGS: u16 = 0x0001;
const CHUNK_RESOURCE_IDS: u16 = 0x0180;
const CHUNK_START: u16 = 0x0102;
const CHUNK_END: u16 = 0x0103;
/// The string pool's flag for UTF-8 (UTF-16 without it).
const POOL_UTF8: u32 = 1 << 8;
/// `android:name` and `android:required`, as Android knows them.
const ID_NAME: u32 = 0x0101_0003;
const ID_REQUIRED: u32 = 0x0101_028e;
const TYPE_STRING: u8 = 0x03;
const TYPE_BOOL: u8 = 0x12;
const NONE: u32 = u32::MAX;
const ANDROID: &str = "http://schemas.android.com/apk/res/android";

/// A `<uses-feature>` to add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feature {
    pub name: String,
    /// Whether the app is only for headsets that have it.
    pub required: bool,
}

fn u16_at(b: &[u8], at: usize) -> Result<u16> {
    let v = b.get(at..at + 2).context("the manifest ends too early")?;
    Ok(u16::from_le_bytes([v[0], v[1]]))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    let v = b.get(at..at + 4).context("the manifest ends too early")?;
    Ok(u32::from_le_bytes([v[0], v[1], v[2], v[3]]))
}

/// One chunk: its type, the length of its header and all its bytes.
struct Chunk<'a> {
    kind: u16,
    header: usize,
    bytes: &'a [u8],
}

/// Splits what follows a chunk's header into the chunks in it.
fn chunks(mut rest: &[u8]) -> Result<Vec<Chunk<'_>>> {
    let mut out = Vec::new();
    while !rest.is_empty() {
        let (kind, header) = (u16_at(rest, 0)?, u16_at(rest, 2)? as usize);
        let size = u32_at(rest, 4)? as usize;
        ensure!(
            header >= 8 && header <= size && size <= rest.len(),
            "the manifest has a broken chunk"
        );
        let (bytes, after) = rest.split_at(size);
        out.push(Chunk {
            kind,
            header,
            bytes,
        });
        rest = after;
    }
    Ok(out)
}

/// The strings of a string pool chunk.
fn read_pool(c: &Chunk) -> Result<Vec<String>> {
    let b = c.bytes;
    let count = u32_at(b, 8)? as usize;
    ensure!(u32_at(b, 12)? == 0, "the manifest's strings have styles");
    let utf8 = u32_at(b, 16)? & POOL_UTF8 != 0;
    let start = u32_at(b, 20)? as usize;
    ensure!(
        count <= b.len() / 4,
        "the manifest has a broken string pool"
    );
    let text = |from: usize, len: usize| {
        b.get(from..from + len)
            .context("a string of the manifest ends too early")
    };
    (0..count)
        .map(|i| {
            let mut at = start + u32_at(b, c.header + 4 * i)? as usize;
            if utf8 {
                // Its length in characters, then in bytes: one byte each, two when the
                // first one's top bit is set.
                let mut len = 0;
                for _ in 0..2 {
                    let first = text(at, 1)?[0] as usize;
                    at += 1;
                    len = first;
                    if first & 0x80 != 0 {
                        len = (first & 0x7f) << 8 | text(at, 1)?[0] as usize;
                        at += 1;
                    }
                }
                Ok(String::from_utf8(text(at, len)?.to_vec())?)
            } else {
                let mut len = u16_at(b, at)? as usize;
                at += 2;
                if len & 0x8000 != 0 {
                    len = (len & 0x7fff) << 16 | u16_at(b, at)? as usize;
                    at += 2;
                }
                let units: Vec<u16> = text(at, 2 * len)?
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|u| u16::from_le_bytes(*u))
                    .collect();
                Ok(String::from_utf16(&units)?)
            }
        })
        .collect()
}

/// A string pool chunk of `strings`, in UTF-16 (which every Android version reads).
fn write_pool(strings: &[String]) -> Result<Vec<u8>> {
    const HEADER: usize = 28;
    let (mut offsets, mut text) = (Vec::new(), Vec::new());
    for s in strings {
        offsets.extend((text.len() as u32).to_le_bytes());
        let units: Vec<u16> = s.encode_utf16().collect();
        let len = u16::try_from(units.len())
            .ok()
            .filter(|l| *l < 0x8000)
            .context("a string of the manifest is too long")?;
        text.extend(len.to_le_bytes());
        text.extend(units.iter().flat_map(|u| u.to_le_bytes()));
        text.extend([0, 0]);
    }
    text.resize(text.len().next_multiple_of(4), 0);
    let start = HEADER + offsets.len();
    let mut out = Vec::with_capacity(start + text.len());
    out.extend(CHUNK_STRINGS.to_le_bytes());
    out.extend((HEADER as u16).to_le_bytes());
    for v in [
        (start + text.len()) as u32,
        strings.len() as u32,
        0, // styles
        0, // flags: UTF-16, not sorted
        start as u32,
        0, // where the styles start
    ] {
        out.extend(v.to_le_bytes());
    }
    out.extend(offsets);
    out.extend(text);
    Ok(out)
}

/// The manifest being changed: its strings, and what its attribute names mean.
struct Names {
    strings: Vec<String>,
    ids: Vec<u32>,
}

impl Names {
    /// The index of `s` in the pool, added at its end when it isn't there.
    fn index(&mut self, s: &str) -> u32 {
        let at = self.strings.iter().position(|x| x == s);
        at.unwrap_or_else(|| {
            self.strings.push(s.to_string());
            self.strings.len() - 1
        }) as u32
    }

    fn get(&self, i: u32) -> Option<&str> {
        self.strings.get(i as usize).map(String::as_str)
    }

    /// The index of the attribute name with resource id `id`. Those names are the first in
    /// the pool, so one that isn't there can't be added.
    fn attribute(&self, id: u32) -> Result<u32> {
        let at = self.ids.iter().position(|x| *x == id);
        Ok(at.context("the manifest doesn't use an attribute the new elements need")? as u32)
    }

    /// The tag of a start element, and its `android:name`.
    fn element(&self, c: &Chunk) -> Result<(&str, Option<&str>)> {
        let b = c.bytes;
        let tag = self
            .get(u32_at(b, c.header + 4)?)
            .context("an element of the manifest has no name")?;
        let first = c.header + u16_at(b, c.header + 8)? as usize;
        let size = u16_at(b, c.header + 10)? as usize;
        let mut name = None;
        for i in 0..u16_at(b, c.header + 12)? as usize {
            let at = first + i * size;
            let key = u32_at(b, at + 4)? as usize;
            if self.ids.get(key) == Some(&ID_NAME) {
                name = self.get(u32_at(b, at + 8)?);
            }
        }
        Ok((tag, name))
    }

    /// `<tag android:…/>` as its two chunks. An attribute is its resource id, type and
    /// value.
    fn write(&mut self, line: u32, tag: &str, attributes: &[(u32, u8, u32)]) -> Result<Vec<u8>> {
        let android =
            self.strings
                .iter()
                .position(|s| s == ANDROID)
                .context("the manifest doesn't name Android's attributes")? as u32;
        let tag = self.index(tag);
        let head = |kind: u16, size: usize| {
            let mut b = Vec::new();
            b.extend(kind.to_le_bytes());
            b.extend(16u16.to_le_bytes());
            // Its size and line, no comment; no namespace, and the tag.
            for v in [size as u32, line, NONE, NONE, tag] {
                b.extend(v.to_le_bytes());
            }
            b
        };
        let mut out = head(CHUNK_START, 36 + 20 * attributes.len());
        // Where the attributes start, the size of one, how many; no id, class or style.
        for v in [20, 20, attributes.len() as u16, 0, 0, 0] {
            out.extend(v.to_le_bytes());
        }
        for (id, kind, value) in attributes {
            let raw = if *kind == TYPE_STRING { *value } else { NONE };
            for v in [android, self.attribute(*id)?, raw] {
                out.extend(v.to_le_bytes());
            }
            out.extend(8u16.to_le_bytes());
            out.extend([0, *kind]);
            out.extend(value.to_le_bytes());
        }
        out.extend(head(CHUNK_END, 24));
        Ok(out)
    }
}

/// Pure: the compiled manifest `xml` with `permissions` and `features` it doesn't have yet.
pub fn add(xml: &[u8], permissions: &[String], features: &[Feature]) -> Result<Vec<u8>> {
    ensure!(
        u16_at(xml, 0)? == CHUNK_XML && u32_at(xml, 4)? as usize == xml.len(),
        "not a compiled manifest"
    );
    let header = u16_at(xml, 2)? as usize;
    let all = chunks(xml.get(header..).context("the manifest is empty")?)?;
    let (pool, rest) = match all.split_first() {
        Some((p, rest)) if p.kind == CHUNK_STRINGS => (p, rest),
        _ => bail!("the manifest has no strings"),
    };
    let mut names = Names {
        strings: read_pool(pool)?,
        ids: Vec::new(),
    };
    if let Some(c) = rest.iter().find(|c| c.kind == CHUNK_RESOURCE_IDS) {
        names.ids = (c.header..c.bytes.len())
            .step_by(4)
            .map(|at| u32_at(c.bytes, at))
            .collect::<Result<_>>()?;
    }

    let mut have = Vec::new();
    let mut application = None;
    for (i, c) in rest
        .iter()
        .enumerate()
        .filter(|(_, c)| c.kind == CHUNK_START)
    {
        match names.element(c)? {
            ("application", _) => application = application.or(Some(i)),
            (tag, Some(name)) => have.push(format!("{tag} {name}")),
            _ => {}
        }
    }
    let application = application.context("the manifest has no application")?;
    let line = u32_at(rest[application].bytes, 8)?;

    let mut new = Vec::new();
    for p in permissions {
        if !have.contains(&format!("uses-permission {p}")) {
            let name = names.index(p);
            new.extend(names.write(line, "uses-permission", &[(ID_NAME, TYPE_STRING, name)])?);
        }
    }
    for f in features {
        if !have.contains(&format!("uses-feature {}", f.name)) {
            let name = names.index(&f.name);
            let required = if f.required { u32::MAX } else { 0 };
            new.extend(names.write(
                line,
                "uses-feature",
                &[
                    (ID_NAME, TYPE_STRING, name),
                    (ID_REQUIRED, TYPE_BOOL, required),
                ],
            )?);
        }
    }
    if new.is_empty() {
        return Ok(xml.to_vec());
    }

    let mut out = xml[..header].to_vec();
    out.extend(write_pool(&names.strings)?);
    for (i, c) in rest.iter().enumerate() {
        if i == application {
            out.extend_from_slice(&new);
        }
        out.extend_from_slice(c.bytes);
    }
    let size = out.len() as u32;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A small compiled manifest: `<manifest><uses-permission INTERNET/>
    /// <application/></manifest>`.
    pub fn sample() -> Vec<u8> {
        let mut names = Names {
            strings: ["name", "required", ANDROID, "manifest", "application"]
                .map(String::from)
                .to_vec(),
            ids: vec![ID_NAME, ID_REQUIRED],
        };
        let internet = names.index("android.permission.INTERNET");
        let permission = names
            .write(11, "uses-permission", &[(ID_NAME, TYPE_STRING, internet)])
            .unwrap();
        let manifest = names.write(2, "manifest", &[]).unwrap();
        let application = names.write(17, "application", &[]).unwrap();
        let mut body = write_pool(&names.strings).unwrap();
        body.extend(CHUNK_RESOURCE_IDS.to_le_bytes());
        body.extend(8u16.to_le_bytes());
        body.extend(16u32.to_le_bytes());
        body.extend(names.ids.iter().flat_map(|i| i.to_le_bytes()));
        let (open, close) = manifest.split_at(36);
        for part in [open, &permission, &application, close] {
            body.extend_from_slice(part);
        }
        let mut xml = CHUNK_XML.to_le_bytes().to_vec();
        xml.extend(8u16.to_le_bytes());
        xml.extend((body.len() as u32 + 8).to_le_bytes());
        xml.extend(body);
        xml
    }

    /// The elements of a compiled manifest, in order: tag and `android:name`.
    pub fn elements(xml: &[u8]) -> Vec<(String, Option<String>)> {
        let all = chunks(&xml[8..]).unwrap();
        let ids = all.iter().find(|c| c.kind == CHUNK_RESOURCE_IDS).unwrap();
        let names = Names {
            strings: read_pool(&all[0]).unwrap(),
            ids: (ids.header..ids.bytes.len())
                .step_by(4)
                .map(|at| u32_at(ids.bytes, at).unwrap())
                .collect(),
        };
        all.iter()
            .filter(|c| c.kind == CHUNK_START)
            .map(|c| names.element(c).unwrap())
            .map(|(t, n)| (t.to_string(), n.map(String::from)))
            .collect()
    }

    #[test]
    fn adds_what_is_missing_before_the_application() {
        let feature = Feature {
            name: "oculus.software.handtracking".into(),
            required: false,
        };
        let permissions = [
            "android.permission.INTERNET".to_string(),
            "com.oculus.permission.HAND_TRACKING".to_string(),
        ];
        let out = add(&sample(), &permissions, std::slice::from_ref(&feature)).unwrap();
        assert_eq!(u32_at(&out, 4).unwrap() as usize, out.len());
        let want = [
            ("manifest", None),
            ("uses-permission", Some("android.permission.INTERNET")),
            (
                "uses-permission",
                Some("com.oculus.permission.HAND_TRACKING"),
            ),
            ("uses-feature", Some("oculus.software.handtracking")),
            ("application", None),
        ];
        let want: Vec<_> = want
            .into_iter()
            .map(|(t, n)| (t.to_string(), n.map(String::from)))
            .collect();
        assert_eq!(elements(&out), want);
        // All there already: not a byte changes.
        assert_eq!(add(&out, &permissions, &[feature]).unwrap(), out);
    }

    #[test]
    fn a_broken_manifest_is_refused() {
        let xml = sample();
        let p = ["x.Y".to_string()];
        assert!(add(b"", &p, &[]).is_err());
        assert!(add(b"<manifest/>", &p, &[]).is_err());
        for cut in 1..xml.len() {
            let mut short = xml[..cut].to_vec();
            if cut >= 8 {
                short[4..8].copy_from_slice(&(cut as u32).to_le_bytes());
            }
            let _ = add(&short, &p, &[]); // never a panic
        }
        for at in 0..xml.len() {
            let mut bad = xml.clone();
            bad[at] ^= 0xff;
            let _ = add(&bad, &p, &[]);
        }
    }
}
