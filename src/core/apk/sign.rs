//! Signs an APK the way Android checks it: APK Signature Scheme v2 and v3
//! (source.android.com/docs/security/features/apksigning). Both sit in one block between
//! the zip's files and its directory, and cover every byte of the APK around it. The older
//! v1 (a signed list inside the zip) is for Android 6 and before, which no Quest runs.

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use super::key::{self, SigningKey};

const MAGIC: &[u8; 16] = b"APK Sig Block 42";
const V2: u32 = 0x7109_871a;
const V3: u32 = 0xf053_68c0;
/// RSA PKCS#1 v1.5 with SHA-256, over 1 MiB chunks.
const RSA_SHA256: u32 = 0x0103;
/// In a v2 signature: "this APK has a v3 one too", so taking v3 out is noticed.
const STRIPPING_PROTECTION: u32 = 0xbeef_f00d;
/// The Android versions the v3 signer is for: 9 (the first that reads v3) and all later.
const FROM_SDK: u32 = 28;
const TO_SDK: u32 = i32::MAX as u32;
const CHUNK: usize = 1 << 20;
const END: &[u8; 4] = b"PK\x05\x06";
const END_LEN: usize = 22;

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The start of the zip's directory and of its end record. The APKs made here have no zip
/// comment, so the end record is the last thing in the file.
fn directory(apk: &[u8]) -> Result<(usize, usize)> {
    let end = apk.len().checked_sub(END_LEN).context("not an APK")?;
    let start = u32_at(apk, end + 16).context("not an APK")? as usize;
    let size = u32_at(apk, end + 12).context("not an APK")? as usize;
    ensure!(
        apk[end..].starts_with(END) && start.checked_add(size) == Some(end),
        "not an APK"
    );
    Ok((start, end))
}

/// The digest both schemes sign: over the files, the directory and the end record, which is
/// taken as if the directory followed the files directly.
fn digest(files: &[u8], directory: &[u8], end: &[u8]) -> Vec<u8> {
    let mut end = end.to_vec();
    end[16..20].copy_from_slice(&(files.len() as u32).to_le_bytes());
    let parts = [files, directory, &end];
    let count: usize = parts.iter().map(|p| p.len().div_ceil(CHUNK)).sum();
    let mut top = Sha256::new();
    top.update([0x5a]);
    top.update((count as u32).to_le_bytes());
    for chunk in parts.iter().flat_map(|p| p.chunks(CHUNK)) {
        let mut h = Sha256::new();
        h.update([0xa5]);
        h.update((chunk.len() as u32).to_le_bytes());
        h.update(chunk);
        top.update(h.finalize());
    }
    top.finalize().to_vec()
}

/// `parts` in a row, with their length in front.
fn sized(parts: &[&[u8]]) -> Vec<u8> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let mut out = (len as u32).to_le_bytes().to_vec();
    parts.iter().for_each(|p| out.extend_from_slice(p));
    out
}

/// One scheme's signature: a list with one signer.
fn signature(v3: bool, digest: &[u8], key: &SigningKey) -> Result<Vec<u8>> {
    let algorithm = RSA_SHA256.to_le_bytes();
    let sdks = [FROM_SDK.to_le_bytes(), TO_SDK.to_le_bytes()].concat();
    let digests = sized(&[&sized(&[&algorithm, &sized(&[digest])])]);
    let certificates = sized(&[&sized(&[key.certificate()])]);
    let signed = if v3 {
        [digests, certificates, sdks.clone(), sized(&[])].concat()
    } else {
        let note = [STRIPPING_PROTECTION.to_le_bytes(), 3u32.to_le_bytes()].concat();
        [digests, certificates, sized(&[&sized(&[&note])])].concat()
    };
    let sig = key.sign(&signed)?;
    let signatures = sized(&[&sized(&[&algorithm, &sized(&[&sig])])]);
    let public = sized(&[key.public()]);
    let sdks: &[u8] = if v3 { &sdks } else { &[] };
    let signer = sized(&[&sized(&[&signed]), sdks, &signatures, &public]);
    Ok(sized(&[&signer]))
}

/// Pure (but for the signature's blinding): the unsigned `apk`, signed with `key`.
pub fn sign(apk: &[u8], key: &SigningKey) -> Result<Vec<u8>> {
    let (dir, end) = directory(apk)?;
    let digest = digest(&apk[..dir], &apk[dir..end], &apk[end..]);
    let mut pairs = Vec::new();
    for (id, v3) in [(V2, false), (V3, true)] {
        let value = signature(v3, &digest, key)?;
        pairs.extend((value.len() as u64 + 4).to_le_bytes());
        pairs.extend(id.to_le_bytes());
        pairs.extend(value);
    }
    // Its size, before and after what is in it, doesn't count the first of the two.
    let size = (pairs.len() as u64 + 8 + MAGIC.len() as u64).to_le_bytes();
    let block = [&size[..], &pairs, &size, MAGIC].concat();

    let mut out = Vec::with_capacity(apk.len() + block.len());
    out.extend_from_slice(&apk[..dir]);
    out.extend_from_slice(&block);
    out.extend_from_slice(&apk[dir..]);
    let moved = u32::try_from(dir + block.len()).context("the APK is too big")?;
    let at = out.len() - END_LEN + 16;
    out[at..at + 4].copy_from_slice(&moved.to_le_bytes());
    Ok(out)
}

/// Takes the next length and what it counts off the front of `b`.
fn take<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = u32_at(b, 0)? as usize;
    let out = b.get(4..4 + len)?;
    *b = &b[4 + len..];
    Some(out)
}

/// The value of scheme `id` in the block in front of the directory, and where the block
/// starts.
fn find(apk: &[u8], dir: usize, id: u32) -> Option<(&[u8], usize)> {
    let u64_at = |at: usize| -> Option<usize> {
        let b = apk.get(at..at + 8)?.try_into().ok()?;
        usize::try_from(u64::from_le_bytes(b)).ok()
    };
    let tail = dir.checked_sub(24)?;
    if apk.get(tail + 8..dir)? != MAGIC {
        return None;
    }
    let start = dir.checked_sub(u64_at(tail)?.checked_add(8)?)?;
    let mut at = start + 8;
    while at < tail {
        let len = u64_at(at)?;
        let pair = apk.get(at + 8..at.checked_add(8)?.checked_add(len)?)?;
        if u32_at(pair, 0)? == id {
            return Some((&pair[4..], start));
        }
        at += 8 + len;
    }
    None
}

/// Whether scheme `id`'s signature is `key`'s and fits the APK's bytes.
fn scheme_ok(apk: &[u8], id: u32, key: &SigningKey) -> Option<bool> {
    let (dir, end) = directory(apk).ok()?;
    let (mut value, start) = find(apk, dir, id)?;
    let mut signers = take(&mut value)?;
    let mut signer = take(&mut signers)?;
    let signed = take(&mut signer)?;
    if id == V3 {
        signer = signer.get(8..)?;
    }
    let mut signatures = take(&mut signer)?;
    let public = take(&mut signer)?;
    let mut sig = take(&mut signatures)?.get(4..)?;
    let sig = take(&mut sig)?;
    let mut parts = signed;
    let mut digests = take(&mut parts)?;
    let mut named = take(&mut digests)?.get(4..)?;
    let named = take(&mut named)?;
    let mut certificates = take(&mut parts)?;
    let certificate = take(&mut certificates)?;
    Some(
        signers.is_empty()
            && public == key.public()
            && certificate == key.certificate()
            && key::verify(public, signed, sig)
            && named == digest(&apk[..start], &apk[dir..end], &apk[end..]),
    )
}

/// Pure: whether `apk` carries `key`'s v2 and v3 signatures and both fit its bytes: read
/// back before an APK goes anywhere near a headset.
pub fn verified(apk: &[u8], key: &SigningKey) -> bool {
    [V2, V3]
        .into_iter()
        .all(|id| scheme_ok(apk, id, key) == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip(len: usize) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        z.start_file("a.bin", o).unwrap();
        z.write_all(&vec![7; len]).unwrap();
        z.finish().unwrap().into_inner()
    }

    #[test]
    fn a_signed_apk_verifies_and_a_changed_one_does_not() {
        let key = SigningKey::generate().unwrap();
        // Over one chunk, so the chunks are counted too.
        let plain = zip(CHUNK + 5000);
        assert!(!verified(&plain, &key));
        let apk = sign(&plain, &key).unwrap();
        assert!(verified(&apk, &key));
        assert!(!verified(&apk, &SigningKey::generate().unwrap()));
        // Still a zip with the same file.
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(&apk)).unwrap();
        assert_eq!(z.by_name("a.bin").unwrap().size(), CHUNK as u64 + 5000);
        // A byte in the files, the signatures, the directory and the end record.
        let (dir, end) = directory(&apk).unwrap();
        for at in [60, CHUNK + 100, dir - 2000, dir + 10, end + 10] {
            let mut bad = apk.clone();
            bad[at] ^= 1;
            assert!(!verified(&bad, &key), "byte {at}");
        }
        assert!(!verified(&apk[..apk.len() - 1], &key));
    }

    #[test]
    fn only_a_zip_is_signed() {
        let key = SigningKey::generate().unwrap();
        assert!(sign(b"", &key).is_err());
        assert!(sign(&[0; 100], &key).is_err());
    }
}
