//! EVR-Runtime's kit for the Quest (`evr-runtime-quest.zip`): what it changes in the
//! original Echo VR app, and putting that into it.
//!
//! `patch.json` in the kit lists whole files to add or replace (which are in the kit),
//! bytes to change inside files of the app, and permissions and features for its manifest.
//! Every file is named with its SHA-256, a changed one with the one before and after, so a
//! kit that doesn't fit the app is refused rather than half applied.

use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read, Seek, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::manifest::{self, Feature};
use crate::core::adb::PACKAGE;
use crate::core::manifest::is_safe_path;

const PATCH: &str = "patch.json";
const MANIFEST: &str = "AndroidManifest.xml";
/// The only layout of `patch.json` there is so far.
const FORMAT: u32 = 1;
/// The most one file of the kit, or one changed file of the app, may unpack to.
const MAX_FILE: u64 = 256 << 20;
/// What files kept uncompressed start on: 4 bytes, and a memory page for libraries.
const ALIGN: u16 = 4;
const ALIGN_LIBRARY: u16 = 16384;

#[derive(Deserialize)]
struct Patch {
    format: u32,
    version: String,
    package: String,
    #[serde(default)]
    add: Vec<File>,
    #[serde(default)]
    replace: Vec<File>,
    #[serde(default)]
    bytes: Vec<Change>,
    #[serde(default)]
    manifest: ManifestChange,
}

/// A whole file: where it goes in the app, and which file of the kit it is.
#[derive(Deserialize)]
struct File {
    path: String,
    from: String,
    sha256: String,
}

/// Bytes to change inside a file of the app.
#[derive(Deserialize)]
struct Change {
    path: String,
    size: u64,
    sha256_before: Vec<String>,
    sha256_after: String,
    runs: Vec<Run>,
}

/// Bytes (hex) that become others of the same length.
#[derive(Deserialize)]
struct Run {
    offset: usize,
    old: String,
    new: String,
}

#[derive(Deserialize, Default)]
struct ManifestChange {
    #[serde(default)]
    add_permissions: Vec<String>,
    #[serde(default)]
    add_features: Vec<FeatureEntry>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FeatureEntry {
    Name(String),
    Full {
        name: String,
        #[serde(default)]
        required: bool,
    },
}

/// A kit, read and checked as far as it can be without the app.
pub struct Kit {
    /// The EVR-Runtime release it is.
    pub version: String,
    add: BTreeMap<String, Vec<u8>>,
    replace: BTreeMap<String, Vec<u8>>,
    change: BTreeMap<String, Change>,
    permissions: Vec<String>,
    features: Vec<Feature>,
}

fn sha256(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn read_member<R: Read + Seek>(zip: &mut ZipArchive<R>, name: &str) -> Result<Vec<u8>> {
    let f = zip
        .by_name(name)
        .with_context(|| format!("{name} is missing"))?;
    let mut out = Vec::new();
    f.take(MAX_FILE + 1).read_to_end(&mut out)?;
    ensure!(out.len() as u64 <= MAX_FILE, "{name} is too big");
    Ok(out)
}

/// A name for the manifest: letters, digits, '.' and '_' only.
fn checked_name(name: String) -> Result<String> {
    let ok = !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_');
    ensure!(ok, "{name:?} isn't a name for a permission or feature");
    Ok(name)
}

impl Kit {
    /// Reads the kit at `path` (whose own checksum the caller checked).
    pub fn open(path: &Path) -> Result<Kit> {
        let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        Kit::read(file).context("This EVR-Runtime release can't be used for the Quest")
    }

    fn read<R: Read + Seek>(from: R) -> Result<Kit> {
        let mut zip = ZipArchive::new(from)?;
        let p: Patch = serde_json::from_slice(&read_member(&mut zip, PATCH)?)
            .with_context(|| format!("{PATCH} can't be read"))?;
        ensure!(
            p.format == FORMAT,
            "it needs a newer launcher (format {})",
            p.format
        );
        ensure!(p.package == PACKAGE, "it is for {}", p.package);

        // Each file of the app is changed in one way only, and never the app's signature;
        // its manifest has its own list.
        let mut seen = HashSet::new();
        let mut check = |path: &str| -> Result<()> {
            let fine = is_safe_path(path) && !path.starts_with("META-INF/") && path != MANIFEST;
            ensure!(fine, "it may not change {path:?}");
            ensure!(seen.insert(path.to_string()), "{path} is in it twice");
            Ok(())
        };
        let mut files = |list: Vec<File>| -> Result<BTreeMap<String, Vec<u8>>> {
            let mut out = BTreeMap::new();
            for f in list {
                check(&f.path)?;
                let data = read_member(&mut zip, &f.from)?;
                let same = sha256(&data).eq_ignore_ascii_case(&f.sha256);
                ensure!(same, "{} doesn't match its checksum", f.from);
                out.insert(f.path, data);
            }
            Ok(out)
        };
        let (add, replace) = (files(p.add)?, files(p.replace)?);
        let mut change = BTreeMap::new();
        for c in p.bytes {
            check(&c.path)?;
            change.insert(c.path.clone(), c);
        }
        let permissions = p.manifest.add_permissions.into_iter().map(checked_name);
        let features = p.manifest.add_features.into_iter().map(|f| {
            let (name, required) = match f {
                FeatureEntry::Name(name) => (name, false),
                FeatureEntry::Full { name, required } => (name, required),
            };
            Ok(Feature {
                name: checked_name(name)?,
                required,
            })
        });
        Ok(Kit {
            version: p.version,
            add,
            replace,
            change,
            permissions: permissions.collect::<Result<_>>()?,
            features: features.collect::<Result<_>>()?,
        })
    }

    /// The original app at `apk` with the kit in it: complete, but not signed yet.
    pub fn apply(&self, apk: &Path, cancel: &AtomicBool) -> Result<Vec<u8>> {
        let file = std::fs::File::open(apk).with_context(|| format!("open {}", apk.display()))?;
        let size = file.metadata()?.len();
        self.build(std::io::BufReader::new(file), size, cancel)
    }

    fn build<R: Read + Seek>(&self, from: R, size: u64, cancel: &AtomicBool) -> Result<Vec<u8>> {
        const FITS: &str = "This EVR-Runtime release doesn't fit the original Echo VR";
        let mut app = ZipArchive::new(from).context(FITS)?;
        let names: HashSet<String> = app.file_names().map(String::from).collect();
        for path in self.add.keys() {
            ensure!(!names.contains(path), "{FITS}: {path} is there already");
        }
        let needed = self.replace.keys().chain(self.change.keys());
        for path in needed.map(String::as_str).chain([MANIFEST]) {
            ensure!(names.contains(path), "{FITS}: {path} is missing");
        }

        let mut out = ZipWriter::new(Cursor::new(Vec::with_capacity(size as usize + (8 << 20))));
        for i in 0..app.len() {
            if cancel.load(Ordering::Relaxed) {
                return Err(crate::core::http::Cancelled.into());
            }
            let (name, method) = {
                let f = app.by_index_raw(i)?;
                (f.name().to_string(), f.compression())
            };
            if is_signature(&name) {
                continue;
            }
            if let Some(data) = self.replace.get(&name) {
                put(&mut out, &name, method, data)?;
            } else if let Some(c) = self.change.get(&name) {
                let data = c.apply(read_member(&mut app, &name)?).context(FITS)?;
                put(&mut out, &name, method, &data)?;
            } else if name == MANIFEST {
                let xml = read_member(&mut app, &name)?;
                let xml = manifest::add(&xml, &self.permissions, &self.features).context(FITS)?;
                put(&mut out, &name, method, &xml)?;
            } else if method == CompressionMethod::Stored {
                // Written anew, for its place in the file.
                put(&mut out, &name, method, &read_member(&mut app, &name)?)?;
            } else {
                out.raw_copy_file(app.by_index_raw(i)?)?;
            }
        }
        for (name, data) in &self.add {
            put(&mut out, name, CompressionMethod::Deflated, data)?;
        }
        Ok(out.finish()?.into_inner())
    }
}

/// The original app's own signature, which can't fit any more.
fn is_signature(name: &str) -> bool {
    let Some(file) = name.strip_prefix("META-INF/") else {
        return false;
    };
    let file = file.to_ascii_uppercase();
    file == "MANIFEST.MF"
        || [".SF", ".RSA", ".DSA", ".EC"]
            .iter()
            .any(|e| file.ends_with(e))
}

fn put<W: Write + Seek>(
    out: &mut ZipWriter<W>,
    name: &str,
    method: CompressionMethod,
    data: &[u8],
) -> Result<()> {
    let mut o = SimpleFileOptions::default().compression_method(method);
    if method == CompressionMethod::Stored {
        let library = name.ends_with(".so");
        o = o.with_alignment(if library { ALIGN_LIBRARY } else { ALIGN });
    }
    out.start_file(name, o)?;
    out.write_all(data)?;
    Ok(())
}

impl Change {
    /// The file `data` with the changes in it, checked before and after.
    fn apply(&self, mut data: Vec<u8>) -> Result<Vec<u8>> {
        let path = &self.path;
        let was = sha256(&data);
        let known = self
            .sha256_before
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&was));
        ensure!(
            data.len() as u64 == self.size && known,
            "{path} is another version"
        );
        for r in &self.runs {
            let (old, new) = (hex::decode(&r.old)?, hex::decode(&r.new)?);
            let here = r
                .offset
                .checked_add(old.len())
                .and_then(|end| data.get_mut(r.offset..end));
            match here {
                Some(b) if new.len() == old.len() && *b == old[..] => b.copy_from_slice(&new),
                _ => bail!("{path} differs at {:#x}", r.offset),
            }
        }
        ensure!(
            sha256(&data).eq_ignore_ascii_case(&self.sha256_after),
            "{path} came out wrong"
        );
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::apk::{key::SigningKey, manifest::tests as axml, sign};
    use serde_json::json;

    const LIB: &str = "lib/arm64-v8a/libr15.so";

    fn zip_of(files: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
        let mut z = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data, method) in files {
            let o = SimpleFileOptions::default().compression_method(*method);
            z.start_file(*name, o).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    fn app() -> Vec<u8> {
        use CompressionMethod::{Deflated, Stored};
        zip_of(&[
            (MANIFEST, &axml::sample(), Deflated),
            ("odd.txt", b"abc", Stored),
            ("resources.arsc", b"table", Stored),
            (LIB, b"the game", Deflated),
            ("lib/arm64-v8a/libvrapi.so", b"old", Deflated),
            ("META-INF/MANIFEST.MF", b"x", Deflated),
            ("META-INF/ALIAS_NA.RSA", b"x", Deflated),
            ("META-INF/services/kept", b"x", Deflated),
        ])
    }

    fn patch() -> serde_json::Value {
        json!({
            "format": 1, "version": "1.0.0", "channel": "stable", "package": PACKAGE,
            "add": [{"path": "lib/arm64-v8a/libevr_loader.so", "from": "l.so", "sha256": sha256(b"loader")}],
            "replace": [{"path": "lib/arm64-v8a/libvrapi.so", "from": "v.so", "sha256": sha256(b"new")}],
            "bytes": [{"path": LIB, "size": 8, "sha256_before": [sha256(b"the game")],
                "sha256_after": sha256(b"the gate"),
                "runs": [{"offset": 6, "old": hex::encode("m"), "new": hex::encode("t")}]}],
            "manifest": {"add_permissions": ["a.b.C"], "add_features": ["d.e", {"name": "f.g", "required": true}]}
        })
    }

    fn kit(patch: &serde_json::Value) -> Result<Kit> {
        let d = CompressionMethod::Deflated;
        let text = patch.to_string();
        Kit::read(Cursor::new(zip_of(&[
            (PATCH, text.as_bytes(), d),
            ("l.so", b"loader", d),
            ("v.so", b"new", d),
        ])))
    }

    fn build(k: &Kit, app: Vec<u8>) -> Result<Vec<u8>> {
        let len = app.len() as u64;
        k.build(Cursor::new(app), len, &AtomicBool::new(false))
    }

    #[test]
    fn the_kit_goes_into_the_app() {
        let k = kit(&patch()).unwrap();
        assert_eq!(k.version, "1.0.0");
        let apk = build(&k, app()).unwrap();
        let mut z = ZipArchive::new(Cursor::new(&apk)).unwrap();
        let names: Vec<String> = z.file_names().map(String::from).collect();
        assert_eq!(
            names,
            [
                MANIFEST,
                "odd.txt",
                "resources.arsc",
                LIB,
                "lib/arm64-v8a/libvrapi.so",
                "META-INF/services/kept",
                "lib/arm64-v8a/libevr_loader.so",
            ]
        );
        assert_eq!(read_member(&mut z, LIB).unwrap(), b"the gate");
        let vrapi = read_member(&mut z, "lib/arm64-v8a/libvrapi.so").unwrap();
        assert_eq!(vrapi, b"new");
        let f = z.by_name("resources.arsc").unwrap();
        assert_eq!(f.data_start().unwrap() % 4, 0);
        drop(f);
        let xml = read_member(&mut z, MANIFEST).unwrap();
        let added = |tag: &str, name: &str| {
            axml::elements(&xml).contains(&(tag.to_string(), Some(name.to_string())))
        };
        assert!(added("uses-permission", "a.b.C"));
        assert!(added("uses-feature", "d.e") && added("uses-feature", "f.g"));
        let key = SigningKey::generate().unwrap();
        assert!(sign::verified(&sign::sign(&apk, &key).unwrap(), &key));
    }

    #[test]
    fn a_kit_that_does_not_fit_is_refused() {
        let refused = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut p = patch();
            change(&mut p);
            kit(&p).and_then(|k| build(&k, app())).is_err()
        };
        assert!(!refused(&|_| {}));
        assert!(refused(&|p| p["format"] = json!(2)));
        assert!(refused(&|p| p["package"] = json!("com.readyatdawn.afk")));
        assert!(refused(&|p| p["add"][0]["sha256"] = json!(sha256(b"x"))));
        assert!(refused(&|p| p["add"][0]["from"] = json!("missing.so")));
        assert!(refused(&|p| p["add"][0]["path"] = json!("odd.txt")));
        assert!(refused(&|p| p["replace"][0]["path"] = json!("not/there")));
        for path in ["../x", "/x", "a//b", MANIFEST, "META-INF/x.SF", LIB] {
            assert!(refused(&|p| p["add"][0]["path"] = json!(path)), "{path}");
        }
        assert!(refused(&|p| p["bytes"][0]["size"] = json!(9)));
        assert!(refused(&|p| p["bytes"][0]["sha256_before"] = json!([])));
        assert!(refused(&|p| p["bytes"][0]["sha256_after"] = json!("")));
        assert!(refused(&|p| p["bytes"][0]["runs"][0]["offset"] = json!(8)));
        assert!(refused(&|p| p["bytes"][0]["runs"][0]["old"] = json!("00")));
        assert!(refused(&|p| p["bytes"][0]["runs"][0]["new"] = json!("7474")));
        assert!(refused(
            &|p| p["manifest"]["add_permissions"] = json!(["a b"])
        ));
    }

    #[test]
    fn cancelling_stops_it() {
        let k = kit(&patch()).unwrap();
        let app = app();
        let len = app.len() as u64;
        let e = k
            .build(Cursor::new(app), len, &AtomicBool::new(true))
            .unwrap_err();
        assert!(crate::core::http::is_cancelled(&e));
    }

    /// Makes the real app: the pinned original and the kit in `ECHOVR_TEST_QUEST`
    /// (`echostore.apk`, `evr-runtime-quest.zip`), signed with the `key.pem` there or a new
    /// one. It writes `echo-vr.apk` and `key.pem` there, for apksigner, zipalign and aapt.
    #[test]
    #[ignore = "ECHOVR_TEST_QUEST: a folder with echostore.apk and evr-runtime-quest.zip"]
    fn makes_the_real_app() {
        let dir = std::env::var("ECHOVR_TEST_QUEST").expect("ECHOVR_TEST_QUEST");
        let dir = Path::new(&dir);
        let k = Kit::open(&dir.join("evr-runtime-quest.zip")).unwrap();
        let base = dir.join("echostore.apk");
        let sha = crate::core::launcher::quest::ORIGINAL_SHA256;
        assert!(crate::core::download::sha256_matches(&base, sha));
        let apk = k.apply(&base, &AtomicBool::new(false)).unwrap();
        let key = match std::fs::read_to_string(dir.join("key.pem")) {
            Ok(text) => SigningKey::from_pem(&text).expect("key.pem isn't a key"),
            Err(_) => SigningKey::generate().unwrap(),
        };
        let signed = sign::sign(&apk, &key).unwrap();
        assert!(sign::verified(&signed, &key));
        std::fs::write(dir.join("echo-vr.apk"), &signed).unwrap();
        std::fs::write(dir.join("key.pem"), key.to_pem().unwrap()).unwrap();
        println!("EVR-Runtime {}: {} bytes", k.version, signed.len());
    }
}
