//! Bounded ODX-D subset: named services with a local, fixed 22 HH LL request.
use roxmltree::{Document, Node, ParsingOptions};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::Path;

const LIMIT: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 8192;
const XSI: &str = "http://www.w3.org/2001/XMLSchema-instance";

#[derive(Debug)]
pub(super) struct Parameter {
    pub name: String,
    pub source: String,
    pub did: u16,
}

#[derive(Default, Debug)]
pub(super) struct Catalog {
    pub rows: Vec<Parameter>,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

fn child<'a>(node: Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    let mut children = node.children().filter(|n| n.has_tag_name(name));
    let first = children.next()?;
    children.next().is_none().then_some(first)
}

fn value<'a>(node: Node<'a, 'a>, name: &str) -> Option<&'a str> {
    let field = child(node, name)?;
    if field.children().count() != 1 {
        return None;
    }
    field
        .text()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 160)
}

fn constant(param: Node<'_, '_>, offset: &str, bits: &str) -> Option<u16> {
    let ty = child(param, "DIAG-CODED-TYPE")?;
    if !param.has_tag_name("PARAM")
        || param.attribute((XSI, "type")) != Some("CODED-CONST")
        || value(param, "BYTE-POSITION")? != offset
        || param.children().any(|n| n.has_tag_name("BIT-POSITION"))
            && value(param, "BIT-POSITION")? != "0"
        || ty.attribute((XSI, "type")) != Some("STANDARD-LENGTH-TYPE")
        || ty.attribute("BASE-DATA-TYPE") != Some("A_UINT32")
        || !matches!(
            ty.attribute("IS-HIGHLOW-BYTE-ORDER"),
            None | Some("true" | "1")
        )
        || ty.attribute("BASE-TYPE-ENCODING").is_some()
        || ty.children().any(|n| n.has_tag_name("BIT-MASK"))
        || value(ty, "BIT-LENGTH")? != bits
    {
        return None;
    }
    let raw = value(param, "CODED-VALUE")?;
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16).ok()
    } else {
        raw.parse().ok()
    }
}

fn read_did(request: Node<'_, '_>) -> Option<u16> {
    let mut params = child(request, "PARAMS")?
        .children()
        .filter(Node::is_element);
    let sid = constant(params.next()?, "0", "8")?;
    let did = constant(params.next()?, "1", "16")?;
    (sid == 0x22 && params.next().is_none()).then_some(did)
}

impl Catalog {
    fn skip(&mut self, source: &str, service: &str, reason: &str) {
        self.skipped += 1;
        if self.warnings.len() < 8 {
            self.warnings
                .push(format!("{source} · {service} · {reason}"));
        }
    }

    fn document(&mut self, source: &str, xml: &str) -> Result<(), String> {
        let doc = Document::parse_with_options(
            xml,
            ParsingOptions {
                nodes_limit: 250_000,
                ..Default::default()
            },
        )
        .map_err(|e| format!("{source}: {e}"))?;
        let root = doc.root_element();
        if !root.has_tag_name("ODX") {
            return Err(format!("{source}: expected ODX root"));
        }
        let mut requests = BTreeMap::new();
        for request in root.descendants().filter(|n| n.has_tag_name("REQUEST")) {
            if let Some(id) = request.attribute("ID") {
                if requests.insert(id, read_did(request)).is_some() {
                    return Err(format!("{source}: duplicate request ID"));
                }
            }
        }
        for service in root
            .descendants()
            .filter(|n| n.has_tag_name("DIAG-SERVICE"))
        {
            let Some(name) = value(service, "SHORT-NAME") else {
                self.skip(source, "Unnamed service", "Missing or invalid SHORT-NAME");
                continue;
            };
            let reference =
                child(service, "REQUEST-REF").filter(|r| r.attribute("DOCREF").is_none());
            let Some(request) = reference
                .and_then(|r| r.attribute("ID-REF"))
                .and_then(|id| requests.get(id))
            else {
                self.skip(source, name, "No unique local request");
                continue;
            };
            let Some(did) = *request else {
                self.skip(source, name, "Outside fixed 0x22 profile");
                continue;
            };
            if self.rows.len() >= MAX_ROWS {
                return Err("Too many parameters (limit 8192)".into());
            }
            let layer = service
                .parent_element()
                .and_then(|n| n.parent_element())
                .and_then(|n| value(n, "SHORT-NAME"));
            self.rows.push(Parameter {
                name: name.into(),
                did,
                source: layer.map_or_else(|| source.into(), |l| format!("{source} · {l}")),
            });
        }
        Ok(())
    }

    fn parse(name: &str, data: &[u8]) -> Result<Self, String> {
        let mut catalog = Self::default();
        if name.to_ascii_lowercase().ends_with(".pdx") {
            let mut archive =
                zip::ZipArchive::new(Cursor::new(data)).map_err(|e| format!("Invalid PDX: {e}"))?;
            if archive.len() > 512 {
                return Err("PDX exceeds 512 members".into());
            }
            let mut remaining = LIMIT;
            for index in 0..archive.len() {
                let mut file = archive.by_index(index).map_err(|e| e.to_string())?;
                let member = file.name().to_owned();
                if !member.to_ascii_lowercase().ends_with(".odx-d") {
                    continue;
                }
                if member.len() > 256 || file.size() > remaining as u64 {
                    return Err("PDX name or expanded data exceeds import limits".into());
                }
                let xml = bounded(&mut file, remaining)?;
                remaining -= xml.len();
                catalog.document(
                    &format!("{name} · {member}"),
                    std::str::from_utf8(&xml).map_err(|_| format!("{member}: expected UTF-8"))?,
                )?;
            }
        } else {
            catalog.document(
                name,
                std::str::from_utf8(data).map_err(|_| "Expected UTF-8 ODX")?,
            )?;
        }
        if catalog.rows.is_empty() {
            return Err(format!(
                "No fixed 0x22 services. {}",
                catalog
                    .warnings
                    .first()
                    .map_or("Expected ODX-D definitions.", String::as_str)
            ));
        }
        catalog
            .rows
            .sort_by(|a, b| (a.did, &a.name, &a.source).cmp(&(b.did, &b.name, &b.source)));
        Ok(catalog)
    }
}

fn bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    if data.len() > limit {
        return Err("Import exceeds 16 MiB budget".into());
    }
    Ok(data)
}

pub(super) fn load(path: &Path) -> Result<Catalog, String> {
    if !path.is_file() {
        return Err("Choose a regular ODX-D or PDX file".into());
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let data = bounded(file, LIMIT)?;
    Catalog::parse(
        &path.file_name().unwrap_or_default().to_string_lossy(),
        &data,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const XML: &str = include_str!("../../assets/tests/vehicle.odx-d");

    #[test]
    fn decimal_constants_and_local_references() {
        let c = Catalog::parse("sample.odx-d", XML.as_bytes()).unwrap();
        assert_eq!(c.rows[0].did, 0xf190);
        assert_eq!(c.rows[0].source, "sample.odx-d · Engine");
        assert_eq!(c.rows[0].name, "ReadVehicleIdentificationNumber");
    }

    #[test]
    fn archives_keep_variants_separate_and_skip_unrelated_members() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (file, body) in [
            ("index.xml", String::from("index")),
            ("A.odx-d", XML.into()),
            ("B.ODX-D", XML.replace("61840", "0xF195")),
            ("C.odx-d", XML.replace(">34<", ">46<")),
        ] {
            writer
                .start_file(
                    file,
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated),
                )
                .unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        let c = Catalog::parse("demo.PDX", &bytes).unwrap();
        assert_eq!(c.rows.len(), 2);
        assert_eq!(c.rows[1].did, 0xf195);
        assert_eq!(c.skipped, 1);
        assert!(c.warnings[0].contains("C.odx-d"));
    }

    #[test]
    fn unsupported_requests_do_not_generate_read_choices() {
        for xml in [
            XML.replace("CODED-CONST", "VALUE"),
            XML.replace("ID-REF=", "DOCREF=\"Other\" ID-REF="),
            XML.replace(">34<", ">46<"),
            XML.replace(">61840<", ">65536<"),
            XML.replace(
                "BASE-DATA-TYPE=",
                "IS-HIGHLOW-BYTE-ORDER=\"false\" BASE-DATA-TYPE=",
            ),
            XML.replace("</PARAMS>", "<PARAM/></PARAMS>"),
            XML.replace(
                "</REQUESTS>",
                "<REQUEST ID=\"Demo.Engine.VIN_Request\"/></REQUESTS>",
            ),
            XML.replace("<ODX ", "<!DOCTYPE ODX [<!ENTITY x 'test'>]><ODX "),
        ] {
            assert!(Catalog::parse("bad.odx-d", xml.as_bytes()).is_err());
        }
        assert!(bounded(&b"abc"[..], 2).is_err());
        assert!(Catalog::parse("bad.pdx", b"bad").is_err());
    }
}
