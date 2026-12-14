//! Fast parser for Nix `.drv` files in ATerm format (`Derive(...)`).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context as _;

/// A single output entry declared by a derivation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrvOutput {
    /// Realised store path, or empty string for content-addressed derivations.
    pub(crate) path: String,
}

/// Parsed representation of a Nix `.drv` file.
#[derive(Debug, Clone)]
pub(crate) struct Derivation {
    /// Declared outputs keyed by output name.
    pub(crate) outputs: BTreeMap<String, DrvOutput>,
    /// Input derivations mapped to the output names required from each.
    pub(crate) input_drvs: BTreeMap<String, Vec<String>>,
    /// Resolved `requiredSystemFeatures` from env or `__structuredAttrs` JSON.
    pub(crate) required_system_features: BTreeSet<String>,
}

impl Derivation {
    /// Returns `true` if this derivation requests the `big-parallel` system feature.
    pub(crate) fn is_big_parallel(&self) -> bool {
        self.required_system_features.contains("big-parallel")
    }

    /// Returns the store paths for the requested output names (or all outputs if `wanted` is empty).
    pub(crate) fn output_paths(&self, wanted: &[String]) -> Vec<String> {
        if wanted.is_empty() {
            return self
                .outputs
                .values()
                .filter(|o| !o.path.is_empty())
                .map(|o| o.path.clone())
                .collect();
        }
        wanted
            .iter()
            .filter_map(|name| self.outputs.get(name))
            .filter(|o| !o.path.is_empty())
            .map(|o| o.path.clone())
            .collect()
    }
}

/// Reads and parses a `.drv` file from disk.
pub(crate) fn parse_drv_file(path: &str) -> anyhow::Result<Derivation> {
    let bytes =
        std::fs::read(path).with_context(|| format!("failed to read derivation file '{path}'"))?;
    parse_drv_bytes(&bytes).with_context(|| format!("failed to parse ATerm in '{path}'"))
}

/// Parses a Nix `.drv` ATerm payload from raw bytes.
pub(crate) fn parse_drv_bytes(input: &[u8]) -> anyhow::Result<Derivation> {
    let mut parser = Parser {
        bytes: input,
        pos: 0,
    };
    parser.expect_bytes(b"Derive(")?;

    // 1. outputs: [(name, path, hashAlgo, hash), ...]
    let mut outputs = BTreeMap::new();
    parser.parse_list(|p| {
        p.expect_byte(b'(')?;
        let name = p.parse_string()?;
        p.expect_byte(b',')?;
        let path = p.parse_string()?;
        p.expect_byte(b',')?;
        let _hash_algo = p.parse_string()?;
        p.expect_byte(b',')?;
        let _hash = p.parse_string()?;
        p.expect_byte(b')')?;
        outputs.insert(name, DrvOutput { path });
        Ok(())
    })?;
    parser.expect_byte(b',')?;

    // 2. inputDrvs: [(drvPath, [out1, out2]), ...]
    let mut input_drvs = BTreeMap::new();
    parser.parse_list(|p| {
        p.expect_byte(b'(')?;
        let drv_path = p.parse_string()?;
        p.expect_byte(b',')?;
        let mut outs = Vec::new();
        p.parse_list(|p2| {
            outs.push(p2.parse_string()?);
            Ok(())
        })?;
        p.expect_byte(b')')?;
        input_drvs.insert(drv_path, outs);
        Ok(())
    })?;
    parser.expect_byte(b',')?;

    // 3. inputSrcs: [path, ...]
    parser.parse_list(|p| {
        let _ = p.parse_string()?;
        Ok(())
    })?;
    parser.expect_byte(b',')?;

    // 4. system
    let _system = parser.parse_string()?;
    parser.expect_byte(b',')?;

    // 5. builder
    let _builder = parser.parse_string()?;
    parser.expect_byte(b',')?;

    // 6. args
    parser.parse_list(|p| {
        let _ = p.parse_string()?;
        Ok(())
    })?;
    parser.expect_byte(b',')?;

    // 7. env: [(key, val), ...] — retain only fields needed for feature detection.
    let mut required_system_features = BTreeSet::new();
    parser.parse_list(|p| {
        p.expect_byte(b'(')?;
        let k = p.parse_string()?;
        p.expect_byte(b',')?;
        let v = p.parse_string()?;
        p.expect_byte(b')')?;
        if k == "requiredSystemFeatures" {
            for tok in v.split_whitespace() {
                required_system_features.insert(tok.to_owned());
            }
        } else if k == "__json" {
            extract_structured_features(&v, &mut required_system_features);
        }
        Ok(())
    })?;

    parser.expect_byte(b')')?;

    Ok(Derivation {
        outputs,
        input_drvs,
        required_system_features,
    })
}
/// Extracts `requiredSystemFeatures` from `__structuredAttrs` (`__json`).
fn extract_structured_features(json_str: &str, features: &mut BTreeSet<String>) {
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(json_str)
        && let Some(serde_json::Value::Array(arr)) = map.get("requiredSystemFeatures")
    {
        for item in arr {
            if let Some(s) = item.as_str() {
                features.insert(s.to_owned());
            }
        }
    }
}

/// Cursor-based zero-backtracking ATerm parser.
struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    /// Consumes an exact ASCII prefix.
    fn expect_bytes(&mut self, expected: &[u8]) -> anyhow::Result<()> {
        let end = self.pos + expected.len();
        if self.bytes.get(self.pos..end) != Some(expected) {
            anyhow::bail!(
                "expected '{}' at byte offset {}",
                String::from_utf8_lossy(expected),
                self.pos
            );
        }
        self.pos = end;
        Ok(())
    }

    /// Consumes a single expected byte.
    fn expect_byte(&mut self, expected: u8) -> anyhow::Result<()> {
        match self.bytes.get(self.pos).copied() {
            Some(b) if b == expected => {
                self.pos += 1;
                Ok(())
            }
            other => anyhow::bail!(
                "expected '{}' at offset {}, found {:?}",
                expected as char,
                self.pos,
                other.map(|b| b as char)
            ),
        }
    }

    /// Peeks the current byte without advancing.
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Parses a comma-separated `[...]` list, invoking `item_fn` for each element.
    fn parse_list<F>(&mut self, mut item_fn: F) -> anyhow::Result<()>
    where
        F: FnMut(&mut Self) -> anyhow::Result<()>,
    {
        self.expect_byte(b'[')?;
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            item_fn(self)?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                other => anyhow::bail!(
                    "expected ',' or ']' in list at offset {}, found {:?}",
                    self.pos,
                    other.map(|b| b as char)
                ),
            }
        }
    }

    /// Parses a double-quoted ATerm string with `\n`, `\r`, `\t`, `\\`, `\"` escapes.
    fn parse_string(&mut self) -> anyhow::Result<String> {
        self.expect_byte(b'"')?;
        let mut out = Vec::new();
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => {
                    return Ok(String::from_utf8_lossy(&out).into_owned());
                }
                b'\\' => {
                    let esc = self
                        .peek()
                        .ok_or_else(|| anyhow::anyhow!("unterminated escape at EOF"))?;
                    self.pos += 1;
                    match esc {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'\\' => out.push(b'\\'),
                        b'"' => out.push(b'"'),
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
        anyhow::bail!("unterminated string literal in ATerm")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_drv_with_big_parallel() {
        let sample = br#"Derive([("out","/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo","","")],[("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-bar.drv",["out","dev"])],["/nix/store/cccccccccccccccccccccccccccccccc-src"],"x86_64-linux","/bin/sh",["-e","builder.sh"],[("name","foo"),("requiredSystemFeatures","kvm big-parallel")])"#;
        let drv = parse_drv_bytes(sample).unwrap();
        assert!(drv.is_big_parallel());
        assert_eq!(
            drv.outputs.get("out").unwrap().path,
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo"
        );
        assert_eq!(
            drv.input_drvs
                .get("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-bar.drv")
                .unwrap(),
            &vec!["out".to_owned(), "dev".to_owned()]
        );
    }

    #[test]
    fn parses_structured_attrs_big_parallel() {
        let sample = br#"Derive([("out","/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo","","")],[],[],"x86_64-linux","/bin/sh",[],[("__json","{\"requiredSystemFeatures\":[\"big-parallel\"]}")])"#;
        let drv = parse_drv_bytes(sample).unwrap();
        assert!(drv.is_big_parallel());
    }
}
