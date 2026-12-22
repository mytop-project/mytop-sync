//! What an APK says about itself, read without Android: its package name and
//! version from the binary `AndroidManifest.xml`, the SHA-256 of its signing
//! certificates (APK Signature Scheme v3, else v2, else the v1 JAR
//! signature), and the native ABIs it carries.
//!
//! **Read, not verified.** The certificates are taken from where the
//! signature schemes keep them; no signature is checked here. Full
//! verification belongs to the Android apps installer service
//! (mytop-project/tracker#1011, "Signature verifier"). Between paired devices
//! the files themselves are checked against the SHA-256 their offer names.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use sha2::{Digest, Sha256};

/// What [`read`] found in an APK.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApkInfo {
    pub package: String,
    pub version_code: u64,
    pub version_name: Option<String>,
    /// The SHA-256 of each signer's certificate, lower-case hex; empty when
    /// none could be read.
    pub signers: Vec<String>,
    /// The ABIs under `lib/` (`arm64-v8a`, `x86_64`), sorted.
    pub abis: Vec<String>,
}

/// Why an APK could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ApkError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("it is not a readable APK ({0})")]
    Zip(#[from] zip::result::ZipError),
    #[error("its AndroidManifest.xml could not be read ({0})")]
    Manifest(String),
}

/// Reads [`path`]'s package name, version, signers and ABIs.
pub fn read(path: &Path) -> Result<ApkInfo, ApkError> {
    let mut zip = zip::ZipArchive::new(File::open(path)?)?;
    let mut manifest = Vec::new();
    zip.by_name("AndroidManifest.xml")?.read_to_end(&mut manifest)?;
    let (package, version_code, version_name) = manifest_facts(&manifest).map_err(ApkError::Manifest)?;
    let mut abis = BTreeSet::new();
    let mut v1_blocks = Vec::new();
    for i in 0..zip.len() {
        let entry = zip.by_index(i)?;
        let name = entry.name()?.to_string();
        if let Some(rest) = name.strip_prefix("lib/") {
            if let Some((abi, file)) = rest.split_once('/') {
                if !abi.is_empty() && file.ends_with(".so") && crate::is_abi_name(abi) {
                    abis.insert(abi.to_string());
                }
            }
        }
        let upper = name.to_ascii_uppercase();
        if upper.starts_with("META-INF/") && !upper[9..].contains('/') && [".RSA", ".DSA", ".EC"].iter().any(|s| upper.ends_with(s)) {
            v1_blocks.push(name);
        }
    }
    drop(zip);
    let mut signers = signing_block_signers(path).unwrap_or_default();
    if signers.is_empty() {
        let mut zip = zip::ZipArchive::new(File::open(path)?)?;
        for name in v1_blocks {
            let mut der = Vec::new();
            zip.by_name(&name)?.read_to_end(&mut der)?;
            if let Some(cert) = pkcs7_first_certificate(&der) {
                signers.push(sha256_hex(cert));
            }
        }
    }
    signers.sort();
    signers.dedup();
    Ok(ApkInfo { package, version_code, version_name, signers, abis: abis.into_iter().collect() })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

// The binary XML of AndroidManifest.xml (frameworks/base ResourceTypes.h).

const RES_STRING_POOL_TYPE: u16 = 0x0001;
const RES_XML_RESOURCE_MAP_TYPE: u16 = 0x0180;
const RES_XML_START_ELEMENT_TYPE: u16 = 0x0102;
const UTF8_FLAG: u32 = 1 << 8;
const ATTR_VERSION_CODE: u32 = 0x0101_021b;
const ATTR_VERSION_NAME: u32 = 0x0101_021c;
const TYPE_STRING: u8 = 0x03;
const TYPE_INT_DEC: u8 = 0x10;
const TYPE_INT_HEX: u8 = 0x11;
const NO_ENTRY: u32 = 0xffff_ffff;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// The string pool at [`chunk`]: every string, decoded.
fn string_pool(chunk: &[u8]) -> Option<Vec<String>> {
    let count = u32_at(chunk, 8)? as usize;
    let flags = u32_at(chunk, 16)?;
    let strings_start = u32_at(chunk, 20)? as usize;
    let header = u16_at(chunk, 2)? as usize;
    if count > 1_000_000 {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = strings_start + u32_at(chunk, header + i * 4)? as usize;
        out.push(if flags & UTF8_FLAG != 0 { utf8_string(chunk, off)? } else { utf16_string(chunk, off)? });
    }
    Some(out)
}

fn utf8_string(b: &[u8], mut at: usize) -> Option<String> {
    // Two lengths, each one byte or two with the high bit set: UTF-16 units (skipped), then bytes.
    at += if *b.get(at)? & 0x80 != 0 { 2 } else { 1 };
    let first = *b.get(at)? as usize;
    let len = if first & 0x80 != 0 {
        let second = *b.get(at + 1)? as usize;
        at += 2;
        ((first & 0x7f) << 8) | second
    } else {
        at += 1;
        first
    };
    Some(String::from_utf8_lossy(b.get(at..at + len)?).into_owned())
}

fn utf16_string(b: &[u8], mut at: usize) -> Option<String> {
    let first = u16_at(b, at)? as usize;
    let len = if first & 0x8000 != 0 {
        let second = u16_at(b, at + 2)? as usize;
        at += 4;
        ((first & 0x7fff) << 16) | second
    } else {
        at += 2;
        first
    };
    let units: Vec<u16> = (0..len).map(|i| u16_at(b, at + i * 2)).collect::<Option<_>>()?;
    Some(String::from_utf16_lossy(&units))
}

/// The `<manifest>` element's package, versionCode and versionName.
pub(crate) fn manifest_facts(xml: &[u8]) -> Result<(String, u64, Option<String>), String> {
    if u16_at(xml, 0) != Some(0x0003) {
        return Err("not binary XML".into());
    }
    let mut at = u16_at(xml, 2).ok_or("truncated")? as usize;
    let mut strings: Vec<String> = Vec::new();
    let mut resource_ids: Vec<u32> = Vec::new();
    while at + 8 <= xml.len() {
        let kind = u16_at(xml, at).ok_or("truncated")?;
        let size = u32_at(xml, at + 4).ok_or("truncated")? as usize;
        if size < 8 || at + size > xml.len() {
            return Err("a chunk runs past the end".into());
        }
        let chunk = &xml[at..at + size];
        match kind {
            RES_STRING_POOL_TYPE => strings = string_pool(chunk).ok_or("bad string pool")?,
            RES_XML_RESOURCE_MAP_TYPE => {
                let header = u16_at(chunk, 2).ok_or("truncated")? as usize;
                resource_ids = (header..size).step_by(4).filter_map(|o| u32_at(chunk, o)).collect();
            }
            RES_XML_START_ELEMENT_TYPE => {
                let ext = u16_at(chunk, 2).ok_or("truncated")? as usize;
                let name = u32_at(chunk, ext + 4).ok_or("truncated")? as usize;
                if strings.get(name).map(String::as_str) != Some("manifest") {
                    return Err("the first element is not <manifest>".into());
                }
                let attr_start = u16_at(chunk, ext + 8).ok_or("truncated")? as usize;
                let attr_size = u16_at(chunk, ext + 10).ok_or("truncated")? as usize;
                let count = u16_at(chunk, ext + 12).ok_or("truncated")? as usize;
                let (mut package, mut code, mut version) = (None, None, None);
                for i in 0..count {
                    let a = ext + attr_start + i * attr_size.max(20);
                    let name = u32_at(chunk, a + 4).ok_or("truncated")? as usize;
                    let raw = u32_at(chunk, a + 8).ok_or("truncated")?;
                    let data_type = *chunk.get(a + 15).ok_or("truncated")?;
                    let data = u32_at(chunk, a + 16).ok_or("truncated")?;
                    let id = resource_ids.get(name).copied();
                    let text = |idx: u32| (idx != NO_ENTRY).then(|| strings.get(idx as usize).cloned()).flatten();
                    let attr = strings.get(name).map(String::as_str).unwrap_or("");
                    if id == Some(ATTR_VERSION_CODE) || (id.is_none() && attr == "versionCode") {
                        code = match data_type {
                            TYPE_INT_DEC | TYPE_INT_HEX => Some(data as u64),
                            TYPE_STRING => text(data).and_then(|s| s.parse().ok()),
                            _ => text(raw).and_then(|s| s.parse().ok()),
                        };
                    } else if id == Some(ATTR_VERSION_NAME) || (id.is_none() && attr == "versionName") {
                        version = text(raw).or_else(|| (data_type == TYPE_STRING).then(|| text(data)).flatten());
                    } else if attr == "package" && id.is_none() {
                        package = text(raw).or_else(|| (data_type == TYPE_STRING).then(|| text(data)).flatten());
                    }
                }
                let package = package.ok_or("<manifest> has no package")?;
                return Ok((package, code.unwrap_or(0), version));
            }
            _ => {}
        }
        at += size;
    }
    Err("no <manifest> element".into())
}

// The APK Signing Block (v2 and v3 schemes).

const EOCD_MAGIC: u32 = 0x0605_4b50;
const BLOCK_MAGIC: &[u8; 16] = b"APK Sig Block 42";
const V2_ID: u32 = 0x7109_871a;
const V3_ID: u32 = 0xf053_68c0;

fn read_at(f: &mut File, at: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    f.seek(SeekFrom::Start(at))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// The signers' certificate digests from the APK Signing Block: v3's when it
/// has one, else v2's; none when the APK has no block.
pub(crate) fn signing_block_signers(path: &Path) -> std::io::Result<Vec<String>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let tail_len = len.min(65_557) as usize;
    let tail = read_at(&mut f, len - tail_len as u64, tail_len)?;
    let Some(eocd) = (0..tail.len().saturating_sub(21)).rev().find(|&i| u32_at(&tail, i) == Some(EOCD_MAGIC)) else {
        return Ok(Vec::new());
    };
    let cd_offset = u32_at(&tail, eocd + 16).unwrap_or(0) as u64;
    if cd_offset < 32 || cd_offset > len {
        return Ok(Vec::new());
    }
    let footer = read_at(&mut f, cd_offset - 24, 24)?;
    if &footer[8..24] != BLOCK_MAGIC {
        return Ok(Vec::new());
    }
    let size = u64::from_le_bytes(footer[0..8].try_into().unwrap());
    if size < 24 || size > cd_offset - 8 || size > 64 * 1024 * 1024 {
        return Ok(Vec::new());
    }
    let start = cd_offset - size - 8;
    let block = read_at(&mut f, start + 8, (size - 24) as usize)?;
    let mut pairs = std::collections::HashMap::new();
    let mut at = 0usize;
    while at + 12 <= block.len() {
        let plen = u64::from_le_bytes(block[at..at + 8].try_into().unwrap()) as usize;
        if plen < 4 || at + 8 + plen > block.len() {
            break;
        }
        let id = u32_at(&block, at + 8).unwrap();
        pairs.insert(id, block[at + 12..at + 8 + plen].to_vec());
        at += 8 + plen;
    }
    let value = pairs.get(&V3_ID).or_else(|| pairs.get(&V2_ID));
    Ok(value.map(|v| scheme_signers(v)).unwrap_or_default())
}

/// A u32-length-prefixed piece at [`at`]: the piece and where the next starts.
fn prefixed(b: &[u8], at: usize) -> Option<(&[u8], usize)> {
    let len = u32_at(b, at)? as usize;
    let piece = b.get(at + 4..at + 4 + len)?;
    Some((piece, at + 4 + len))
}

/// Each signer's first certificate (its own) from a v2 or v3 scheme block.
fn scheme_signers(value: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let Some((signers, _)) = prefixed(value, 0) else { return out };
    let mut at = 0;
    while let Some((signer, next)) = prefixed(signers, at) {
        at = next;
        // signer: signed data, signatures, public key; signed data: digests, certificates, ...
        let Some((signed, _)) = prefixed(signer, 0) else { continue };
        let Some((_digests, after)) = prefixed(signed, 0) else { continue };
        let Some((certs, _)) = prefixed(signed, after) else { continue };
        if let Some((first, _)) = prefixed(certs, 0) {
            out.push(sha256_hex(first));
        }
    }
    out
}

// The v1 JAR signature's PKCS#7 SignedData (RFC 2315), read just far enough
// to find the first certificate.

/// One DER element at [`at`]: its tag, its contents, and where the next starts.
fn der(b: &[u8], at: usize) -> Option<(u8, &[u8], usize, usize)> {
    let tag = *b.get(at)?;
    let first = *b.get(at + 1)? as usize;
    let (len, head) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(at + 2 + i)? as usize;
        }
        (len, 2 + n)
    };
    let body = b.get(at + head..at + head + len)?;
    Some((tag, body, at, at + head + len))
}

pub(crate) fn pkcs7_first_certificate(p7: &[u8]) -> Option<&[u8]> {
    // ContentInfo ::= SEQUENCE { contentType OID, [0] EXPLICIT SignedData }
    let (0x30, info, _, _) = der(p7, 0)? else { return None };
    let (0x06, _, _, after_oid) = der(info, 0)? else { return None };
    let (0xa0, explicit, _, _) = der(info, after_oid)? else { return None };
    // SignedData ::= SEQUENCE { version, digestAlgorithms SET, contentInfo, [0] IMPLICIT certificates, ... }
    let (0x30, signed, _, _) = der(explicit, 0)? else { return None };
    let (_, _, _, mut at) = der(signed, 0)?; // version
    let (_, _, _, next) = der(signed, at)?; // digestAlgorithms
    at = next;
    let (_, _, _, next) = der(signed, at)?; // contentInfo
    at = next;
    let (0xa0, certs, _, _) = der(signed, at)? else { return None };
    let (0x30, _, start, end) = der(certs, 0)? else { return None };
    certs.get(start..end)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A binary manifest made by hand: string pool (UTF-16), resource map,
    /// and a <manifest> start element with package, versionCode and versionName.
    pub(crate) fn tiny_manifest(package: &str, code: u32, name: &str) -> Vec<u8> {
        let strings = ["versionCode", "versionName", "package", "manifest", package, name];
        let mut pool_strings = Vec::new();
        let mut offsets = Vec::new();
        for s in strings {
            offsets.push(pool_strings.len() as u32);
            let units: Vec<u16> = s.encode_utf16().collect();
            pool_strings.extend_from_slice(&(units.len() as u16).to_le_bytes());
            for u in units {
                pool_strings.extend_from_slice(&u.to_le_bytes());
            }
            pool_strings.extend_from_slice(&[0, 0]);
        }
        while pool_strings.len() % 4 != 0 {
            pool_strings.push(0);
        }
        let header = 28usize;
        let strings_start = header + offsets.len() * 4;
        let mut pool = Vec::new();
        pool.extend_from_slice(&RES_STRING_POOL_TYPE.to_le_bytes());
        pool.extend_from_slice(&(header as u16).to_le_bytes());
        pool.extend_from_slice(&((strings_start + pool_strings.len()) as u32).to_le_bytes());
        pool.extend_from_slice(&(offsets.len() as u32).to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes());
        pool.extend_from_slice(&(strings_start as u32).to_le_bytes());
        pool.extend_from_slice(&0u32.to_le_bytes());
        for o in offsets {
            pool.extend_from_slice(&o.to_le_bytes());
        }
        pool.extend_from_slice(&pool_strings);

        let mut map = Vec::new();
        map.extend_from_slice(&RES_XML_RESOURCE_MAP_TYPE.to_le_bytes());
        map.extend_from_slice(&8u16.to_le_bytes());
        map.extend_from_slice(&16u32.to_le_bytes());
        map.extend_from_slice(&ATTR_VERSION_CODE.to_le_bytes());
        map.extend_from_slice(&ATTR_VERSION_NAME.to_le_bytes());

        let attr = |name: u32, raw: u32, ty: u8, data: u32| {
            let mut a = Vec::new();
            a.extend_from_slice(&NO_ENTRY.to_le_bytes());
            a.extend_from_slice(&name.to_le_bytes());
            a.extend_from_slice(&raw.to_le_bytes());
            a.extend_from_slice(&8u16.to_le_bytes());
            a.push(0);
            a.push(ty);
            a.extend_from_slice(&data.to_le_bytes());
            a
        };
        let attrs = [attr(0, NO_ENTRY, TYPE_INT_DEC, code), attr(1, 5, TYPE_STRING, 5), attr(2, 4, TYPE_STRING, 4)];
        let mut el = Vec::new();
        el.extend_from_slice(&RES_XML_START_ELEMENT_TYPE.to_le_bytes());
        el.extend_from_slice(&16u16.to_le_bytes());
        let el_size = 16 + 20 + attrs.len() * 20;
        el.extend_from_slice(&(el_size as u32).to_le_bytes());
        el.extend_from_slice(&1u32.to_le_bytes());
        el.extend_from_slice(&NO_ENTRY.to_le_bytes());
        el.extend_from_slice(&NO_ENTRY.to_le_bytes());
        el.extend_from_slice(&3u32.to_le_bytes());
        el.extend_from_slice(&20u16.to_le_bytes());
        el.extend_from_slice(&20u16.to_le_bytes());
        el.extend_from_slice(&(attrs.len() as u16).to_le_bytes());
        el.extend_from_slice(&[0; 6]);
        for a in attrs {
            el.extend_from_slice(&a);
        }

        let mut xml = Vec::new();
        xml.extend_from_slice(&0x0003u16.to_le_bytes());
        xml.extend_from_slice(&8u16.to_le_bytes());
        xml.extend_from_slice(&((8 + pool.len() + map.len() + el.len()) as u32).to_le_bytes());
        xml.extend(pool);
        xml.extend(map);
        xml.extend(el);
        xml
    }

    #[test]
    fn the_manifest_facts_are_read_from_binary_xml() {
        let xml = tiny_manifest("org.example.notes", 42, "4.2.0");
        assert_eq!(manifest_facts(&xml).unwrap(), ("org.example.notes".to_string(), 42, Some("4.2.0".to_string())));
        assert!(manifest_facts(b"<manifest/>").is_err());
        assert!(manifest_facts(&xml[..40]).is_err());
    }

    #[test]
    fn a_v2_scheme_block_gives_each_signers_certificate() {
        let cert = b"pretend DER certificate";
        let p = |b: &[u8]| {
            let mut v = (b.len() as u32).to_le_bytes().to_vec();
            v.extend_from_slice(b);
            v
        };
        let certs = p(&p(cert));
        let mut signed = p(&[]); // digests
        signed.extend(certs);
        let signer = p(&p(&signed));
        let value = p(&signer);
        assert_eq!(scheme_signers(&value), vec![sha256_hex(cert)]);
        assert!(scheme_signers(&[1, 2]).is_empty());
    }

    #[test]
    fn the_first_certificate_comes_out_of_a_pkcs7_block() {
        fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
            let mut v = vec![tag];
            if body.len() < 128 {
                v.push(body.len() as u8);
            } else {
                v.push(0x82);
                v.extend_from_slice(&(body.len() as u16).to_be_bytes());
            }
            v.extend_from_slice(body);
            v
        }
        let cert = tlv(0x30, &[0x02, 0x01, 0x05]);
        let mut signed = tlv(0x02, &[1]);
        signed.extend(tlv(0x31, &[]));
        signed.extend(tlv(0x30, &tlv(0x06, &[1, 2])));
        signed.extend(tlv(0xa0, &cert));
        let mut info = tlv(0x06, &[0x2a, 0x86]);
        info.extend(tlv(0xa0, &tlv(0x30, &signed)));
        let p7 = tlv(0x30, &info);
        assert_eq!(pkcs7_first_certificate(&p7), Some(cert.as_slice()));
        assert_eq!(pkcs7_first_certificate(&[0x30, 0x00]), None);
    }
}
