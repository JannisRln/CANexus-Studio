//! Bounded ODX-D subset: named services with a fixed 22 HH LL request.
mod index;
mod response;
use index::Index;
use roxmltree::{Document, Node, ParsingOptions};
use std::io::{Cursor, Read};
use std::path::Path;

const LIMIT: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 8192;
const XSI: &str = "http://www.w3.org/2001/XMLSchema-instance";

#[derive(Debug, Clone)]
pub(super) struct Parameter {
    pub name: String,
    pub source: String,
    pub did: u16,
    pub layout: Result<response::Layout, &'static str>,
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

    fn document<'a>(
        &mut self,
        source: &str,
        root: Node<'a, 'a>,
        ids: &Index<'a>,
    ) -> Result<(), String> {
        let mut budget = 65_536;
        for layer in root
            .descendants()
            .filter(|n| n.is_element() && index::layer(*n))
        {
            let Some(layer_name) = value(layer, "SHORT-NAME") else {
                self.skip(source, "Unnamed layer", "Invalid SHORT-NAME");
                continue;
            };
            let services = match ids.services(layer, &mut Vec::new(), &mut budget) {
                Ok(s) => s,
                Err(reason) => {
                    self.skip(source, layer_name, reason);
                    continue;
                }
            };
            for (name, service) in services {
                let Some(service) = service else {
                    self.skip(layer_name, name, "Ambiguous inherited or duplicate service");
                    continue;
                };
                if !service.has_tag_name("DIAG-SERVICE") {
                    self.skip(layer_name, name, "Outside diagnostic service profile");
                    continue;
                }
                let Some(request) = child(service, "REQUEST-REF")
                    .and_then(|r| ids.resolve(r))
                    .filter(|n| n.has_tag_name("REQUEST"))
                else {
                    self.skip(source, name, "Missing or ambiguous request reference");
                    continue;
                };
                let Some(did) = read_did(request) else {
                    self.skip(source, name, "Outside fixed 0x22 profile");
                    continue;
                };
                if self.rows.len() >= MAX_ROWS {
                    return Err("Too many parameters (limit 8192)".into());
                }
                self.rows.push(Parameter {
                    layout: response::parse(service, ids, did),
                    name: name.into(),
                    did,
                    source: format!("{source} · {layer_name}"),
                });
            }
        }
        Ok(())
    }

    fn parse(name: &str, data: &[u8]) -> Result<Self, String> {
        let mut catalog = Self::default();
        let mut files = Vec::new();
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
                files.push((
                    format!("{name} · {member}"),
                    String::from_utf8(xml).map_err(|_| format!("{member}: expected UTF-8"))?,
                ));
            }
        } else {
            files.push((
                name.to_owned(),
                std::str::from_utf8(data)
                    .map_err(|_| "Expected UTF-8 ODX")?
                    .to_owned(),
            ));
        }
        let mut docs = Vec::new();
        let mut nodes = 250_000;
        for (source, xml) in &files {
            let doc = Document::parse_with_options(
                xml,
                ParsingOptions {
                    nodes_limit: nodes,
                    ..Default::default()
                },
            )
            .map_err(|e| format!("{source}: {e}"))?;
            nodes = nodes.saturating_sub(doc.descendants().count() as u32);
            docs.push((source, doc));
        }
        let mut ids = Index::default();
        for (source, doc) in &docs {
            ids.add(doc.root_element(), source)?;
        }
        for (source, doc) in &docs {
            catalog.document(source, doc.root_element(), &ids)?;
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

    const XML: &str = include_str!("../../assets/demo-project/vehicle.odx-d");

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

#[cfg(test)]
mod response_tests {
    use super::*;
    const XML: &str = include_str!("../../assets/demo-project/vehicle.odx-d");

    fn parse(xml: &str) -> Result<response::Layout, &'static str> {
        Catalog::parse("test.odx-d", xml.as_bytes())
            .unwrap()
            .rows
            .remove(0)
            .layout
    }

    #[test]
    fn exact_ascii_and_mismatches() {
        let nested = XML.replace(
            r#" REQUEST-BYTE-POS="1" BYTE-LENGTH="2">"#,
            "><REQUEST-BYTE-POS>1</REQUEST-BYTE-POS><BYTE-LENGTH>2</BYTE-LENGTH>",
        );
        assert!(parse(&nested).is_ok());
        let layout = parse(XML).unwrap();
        assert_eq!(
            layout.decode(b"WCNX0DEMO00000001").unwrap(),
            ["VIN · WCNX0DEMO00000001"]
        );
        assert!(layout.decode(b"short").is_err());
        assert!(layout.decode(&[255; 17]).is_err());
        for xml in [
            XML.replace(">98<", ">99<"),
            XML.replace("REQUEST-BYTE-POS=\"1\"", "REQUEST-BYTE-POS=\"2\""),
            XML.replace("ID-REF=\"Demo.VinData\"", "ID-REF=\"missing\""),
            XML.replace(">3<", ">4<"),
        ] {
            assert!(parse(&xml).is_err());
        }
    }

    #[test]
    fn linear_signed_little_endian_with_unit() {
        let xml=XML.replace("A_ASCIISTRING\"","A_INT32\" IS-HIGHLOW-BYTE-ORDER=\"false\"")
            .replace("A_UNICODE2STRING","A_FLOAT64").replace(">136<",">16<")
            .replace(">VIN<",">Temperature<")
            .replace("<CATEGORY>IDENTICAL</CATEGORY>",r#"<CATEGORY>LINEAR</CATEGORY>
            <COMPU-INTERNAL-TO-PHYS><COMPU-SCALES><COMPU-SCALE>
            <LOWER-LIMIT>-100</LOWER-LIMIT><UPPER-LIMIT>100</UPPER-LIMIT>
            <COMPU-RATIONAL-COEFFS><COMPU-NUMERATOR><V>5</V><V>2</V></COMPU-NUMERATOR>
            <COMPU-DENOMINATOR><V>10</V></COMPU-DENOMINATOR></COMPU-RATIONAL-COEFFS>
            </COMPU-SCALE></COMPU-SCALES></COMPU-INTERNAL-TO-PHYS>"#)
            .replace("</DATA-OBJECT-PROP>",r#"<UNIT-REF ID-REF="deg"/></DATA-OBJECT-PROP>"#)
            .replace("</DATA-OBJECT-PROPS>",r#"</DATA-OBJECT-PROPS><UNIT-SPEC><UNITS><UNIT ID="deg"><DISPLAY-NAME>°C</DISPLAY-NAME></UNIT></UNITS></UNIT-SPEC>"#);
        let layout = parse(&xml).unwrap();
        assert_eq!(
            layout.decode(&[0xf6, 0xff]).unwrap(),
            ["Temperature · -1.5 °C"]
        );
        assert!(layout.decode(&[101, 0]).is_err());
        assert!(parse(&xml.replace("<V>10</V>", "<V>0</V>")).is_err());
        assert!(parse(&xml.replace("ID-REF=\"deg\"", "ID-REF=\"missing\"")).is_err());
    }
}

#[cfg(test)]
mod layer_tests {
    use super::*;
    use std::io::Write;
    const BASE: &str = include_str!("../../assets/demo-project/vehicle.odx-d");
    fn package(variant: &str) -> Catalog {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (file, xml) in [("variant.odx-d", variant), ("base.odx-d", BASE)] {
            archive
                .start_file(file, zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(xml.as_bytes()).unwrap();
        }
        Catalog::parse("test.pdx", &archive.finish().unwrap().into_inner()).unwrap()
    }
    const VARIANT: &str = r#"<ODX><DIAG-LAYER-CONTAINER><SHORT-NAME>VariantContainer</SHORT-NAME>
        <ECU-VARIANTS><ECU-VARIANT ID="Child"><SHORT-NAME>ChildEcu</SHORT-NAME>
        <PARENT-REFS><PARENT-REF DOCREF="Demo" DOCTYPE="CONTAINER" ID-REF="Demo.Engine"></PARENT-REF></PARENT-REFS>
        </ECU-VARIANT></ECU-VARIANTS></DIAG-LAYER-CONTAINER></ODX>"#;
    #[test]
    fn inheriting_variant_resolves_across_members_regardless_of_order() {
        let catalog = package(VARIANT);
        assert_eq!(catalog.rows.len(), 2);
        let row = catalog
            .rows
            .iter()
            .find(|r| r.source.contains("ChildEcu"))
            .unwrap();
        assert_eq!(row.did, 0xf190);
        assert!(row.layout.is_ok());
        let excluded=VARIANT.replace("</PARENT-REF>",r#"<NOT-INHERITED-DIAG-COMMS><NOT-INHERITED-DIAG-COMM><DIAG-COMM-SNREF SHORT-NAME="ReadVehicleIdentificationNumber"/></NOT-INHERITED-DIAG-COMM></NOT-INHERITED-DIAG-COMMS></PARENT-REF>"#);
        assert_eq!(package(&excluded).rows.len(), 1);
    }
    #[test]
    fn cycles_and_missing_parents_leave_only_the_valid_base() {
        for variant in [
            VARIANT.replace("Demo.Engine", "missing"),
            VARIANT
                .replace("Demo.Engine", "Child")
                .replace("DOCREF=\"Demo\"", "DOCREF=\"VariantContainer\""),
        ] {
            let catalog = package(&variant);
            assert_eq!(catalog.rows.len(), 1);
            assert_eq!(catalog.skipped, 1);
        }
    }
}
