//! Strict, byte-aligned response layouts. Never guess offsets or units.
use super::index::Index;
use super::{child, constant, value, Node, XSI};

type Parsed<T> = Result<T, &'static str>;

#[derive(Debug, Clone)]
pub(crate) struct Layout(Vec<Field>);

#[derive(Debug, Clone)]
struct Field {
    name: String,
    len: usize,
    kind: Kind,
    unit: String,
}

#[derive(Debug, Clone)]
enum Kind {
    Ascii,
    Bytes,
    Integer {
        signed: bool,
        little: bool,
        scale: Option<Linear>,
    },
}

#[derive(Debug, Clone)]
struct Linear {
    offset: f64,
    slope: f64,
    denominator: f64,
    lower: Option<i64>,
    upper: Option<i64>,
}

fn reference<'a>(node: Node<'a, 'a>, ids: &Index<'a>, tag: &str) -> Parsed<Node<'a, 'a>> {
    ids.resolve(node)
        .filter(|n| n.has_tag_name(tag))
        .ok_or("Missing or incompatible reference")
}

fn required<'a>(node: Node<'a, 'a>, tag: &str) -> Parsed<Node<'a, 'a>> {
    child(node, tag).ok_or("Missing or repeated response element")
}

fn limit(scale: Node<'_, '_>, name: &str) -> Parsed<Option<i64>> {
    if !scale.children().any(|n| n.has_tag_name(name)) {
        return Ok(None);
    }
    let node = required(scale, name)?;
    if !matches!(node.attribute("INTERVAL-TYPE"), None | Some("CLOSED")) {
        return Err("Unsupported scale interval");
    }
    value(scale, name)
        .and_then(|s| s.parse().ok())
        .map(Some)
        .ok_or("Invalid scale limit")
}

fn coefficients(node: Node<'_, '_>) -> Parsed<Vec<f64>> {
    node.children()
        .filter(Node::is_element)
        .map(|v| {
            if !v.has_tag_name("V") {
                return Err("Unsupported coefficient");
            }
            v.text()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .ok_or("Invalid coefficient")
        })
        .collect()
}

fn linear(method: Node<'_, '_>) -> Parsed<Linear> {
    let internal = required(method, "COMPU-INTERNAL-TO-PHYS")?;
    let scale = required(required(internal, "COMPU-SCALES")?, "COMPU-SCALE")?;
    let rational = required(scale, "COMPU-RATIONAL-COEFFS")?;
    let numerator = coefficients(required(rational, "COMPU-NUMERATOR")?)?;
    let denominator = coefficients(required(rational, "COMPU-DENOMINATOR")?)?;
    let ([offset, slope], [denominator]) = (numerator.as_slice(), denominator.as_slice()) else {
        return Err("Non-linear scale");
    };
    if *denominator == 0.0 {
        return Err("Zero denominator");
    }
    Ok(Linear {
        offset: *offset,
        slope: *slope,
        denominator: *denominator,
        lower: limit(scale, "LOWER-LIMIT")?,
        upper: limit(scale, "UPPER-LIMIT")?,
    })
}

fn field<'a>(param: Node<'a, 'a>, ids: &Index<'a>) -> Parsed<Field> {
    let name = value(param, "SHORT-NAME")
        .ok_or("Unnamed value")?
        .to_owned();
    let dop = reference(required(param, "DOP-REF")?, ids, "DATA-OBJECT-PROP")?;
    let ty = required(dop, "DIAG-CODED-TYPE")?;
    if ty.attribute((XSI, "type")) != Some("STANDARD-LENGTH-TYPE")
        || ty.children().any(|n| n.has_tag_name("BIT-MASK"))
        || dop.children().any(|n| n.has_tag_name("INTERNAL-CONSTR"))
    {
        return Err("Variable length, mask or constraint");
    }
    let bits = value(ty, "BIT-LENGTH")
        .and_then(|v| v.parse::<usize>().ok())
        .ok_or("Invalid field length")?;
    if bits == 0 || bits > 4096 || bits % 8 != 0 {
        return Err("Unsupported field width");
    }
    let method = required(dop, "COMPU-METHOD")?;
    let scale = match value(method, "CATEGORY") {
        Some("IDENTICAL") => None,
        Some("LINEAR") => Some(linear(method)?),
        _ => return Err("Unsupported conversion"),
    };
    let encoding = ty.attribute("BASE-TYPE-ENCODING");
    let little = match ty.attribute("IS-HIGHLOW-BYTE-ORDER") {
        None | Some("true" | "1") => false,
        Some("false" | "0") => true,
        _ => return Err("Invalid byte order"),
    };
    let kind = match ty.attribute("BASE-DATA-TYPE") {
        Some("A_ASCIISTRING") if scale.is_none() && matches!(encoding, None | Some("ASCII")) => {
            Kind::Ascii
        }
        Some("A_BYTEFIELD") if scale.is_none() && encoding.is_none() => Kind::Bytes,
        Some("A_UINT32") if bits <= 32 && encoding.is_none() => Kind::Integer {
            signed: false,
            little,
            scale,
        },
        Some("A_INT32") if bits <= 32 && matches!(encoding, None | Some("2C")) => Kind::Integer {
            signed: true,
            little,
            scale,
        },
        _ => return Err("Unsupported encoding"),
    };
    let mut unit = String::new();
    if dop.children().any(|n| n.has_tag_name("UNIT-REF")) {
        let target = reference(required(dop, "UNIT-REF")?, ids, "UNIT")?;
        unit = value(target, "DISPLAY-NAME")
            .or_else(|| value(target, "SHORT-NAME"))
            .ok_or("Unnamed unit")?
            .to_owned();
    }
    Ok(Field {
        name,
        len: bits / 8,
        kind,
        unit,
    })
}

pub(super) fn parse<'a>(service: Node<'a, 'a>, ids: &Index<'a>, did: u16) -> Parsed<Layout> {
    let refs = required(service, "POS-RESPONSE-REFS")?;
    let response = reference(required(refs, "POS-RESPONSE-REF")?, ids, "POS-RESPONSE")?;
    let mut params = required(response, "PARAMS")?
        .children()
        .filter(Node::is_element);
    let sid = params.next().ok_or("Missing response SID")?;
    let echo = params.next().ok_or("Missing response DID")?;
    if constant(sid, "0", "8") != Some(0x62) {
        return Err("Expected positive SID 0x62");
    }
    let echo_field = |name: &str, expected: &str| {
        if echo.children().any(|n| n.has_tag_name(name)) {
            echo.attribute(name).is_none() && value(echo, name) == Some(expected)
        } else {
            echo.attribute(name) == Some(expected)
        }
    };
    let matching = echo.has_tag_name("PARAM")
        && echo.attribute((XSI, "type")) == Some("MATCHING-REQUEST-PARAM")
        && echo_field("REQUEST-BYTE-POS", "1")
        && echo_field("BYTE-LENGTH", "2")
        && value(echo, "BYTE-POSITION") == Some("1")
        && !echo.children().any(|n| n.has_tag_name("BIT-POSITION"));
    if !matching && constant(echo, "1", "16") != Some(did) {
        return Err("Inconsistent response DID");
    }
    let mut offset = 3;
    let mut fields = Vec::new();
    for p in params {
        if fields.len() >= 32
            || !p.has_tag_name("PARAM")
            || p.attribute((XSI, "type")) != Some("VALUE")
            || value(p, "BYTE-POSITION").and_then(|v| v.parse().ok()) != Some(offset)
            || p.children().any(|n| n.has_tag_name("BIT-POSITION"))
                && value(p, "BIT-POSITION") != Some("0")
        {
            return Err("Unsupported field count, offset or type");
        }
        let f = field(p, ids)?;
        offset += f.len;
        fields.push(f);
    }
    if fields.is_empty() || offset > 4095 {
        return Err("Invalid response size");
    }
    Ok(Layout(fields))
}

impl Field {
    fn decode(&self, bytes: &[u8]) -> Parsed<String> {
        match &self.kind {
            Kind::Ascii => {
                if !bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                    return Err("Invalid ASCII");
                }
                Ok(String::from_utf8_lossy(bytes).into_owned())
            }
            Kind::Bytes => Ok(crate::diagnostics::hex(bytes)),
            Kind::Integer { .. } => self.number(bytes).map(|value| value.to_string()),
        }
    }

    fn number(&self, bytes: &[u8]) -> Parsed<f64> {
        let Kind::Integer {
            signed,
            little,
            scale,
        } = &self.kind
        else {
            return Err("Not a numeric field");
        };
        let mut raw = 0_i64;
        for (i, &byte) in bytes.iter().enumerate() {
            let index = if *little { i } else { bytes.len() - 1 - i };
            raw |= i64::from(byte) << (8 * index);
        }
        let bits = bytes.len() * 8;
        if *signed && raw & (1 << (bits - 1)) != 0 {
            raw -= 1 << bits;
        }
        let Some(scale) = scale else {
            return Ok(raw as f64);
        };
        if scale.lower.is_some_and(|min| raw < min) || scale.upper.is_some_and(|max| raw > max) {
            return Err("Value outside scale interval");
        }
        let physical = (scale.offset + scale.slope * raw as f64) / scale.denominator;
        if !physical.is_finite() {
            return Err("Conversion overflow");
        }
        Ok(physical)
    }
}

impl Layout {
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|field| field.name.as_str())
    }

    // Only numeric fields with an unambiguous short name can be rebound.
    pub(crate) fn keys<'a>(
        &'a self,
        ecu: &'a str,
        source: &'a str,
        did: u16,
    ) -> impl Iterator<Item = canexus_core::measurement::UdsSignalKey> + 'a {
        let size = self.size();
        let mut offset = 0;
        self.0.iter().filter_map(move |f| {
            let at = offset;
            offset += f.len;
            let Kind::Integer {
                signed,
                little,
                scale,
            } = &f.kind
            else {
                return None;
            };
            if self.names().filter(|&n| n == f.name).count() != 1 {
                return None;
            }
            let mut layout = format!("v1/{size}/{at}/{}/{signed}/{little}", f.len);
            if let Some(s) = scale {
                layout += &format!(
                    "/{}/{}/{}/{:?}/{:?}",
                    s.offset, s.slope, s.denominator, s.lower, s.upper
                );
            }
            Some(canexus_core::measurement::UdsSignalKey {
                ecu: ecu.into(),
                source: source.into(),
                did,
                field: f.name.clone(),
                unit: f.unit.clone(),
                layout,
            })
        })
    }

    fn size(&self) -> usize {
        self.0.iter().map(|f| f.len).sum()
    }

    pub(crate) fn sample(&self, name: &str, data: &[u8]) -> Option<f64> {
        if data.len() != self.size() {
            return None;
        }
        let mut rest = data;
        for field in &self.0 {
            let (bytes, tail) = rest.split_at(field.len);
            if field.name == name {
                return field.number(bytes).ok();
            }
            rest = tail;
        }
        None
    }
}

impl Layout {
    pub(crate) fn decode(&self, data: &[u8]) -> Parsed<Vec<String>> {
        if data.len() != self.size() {
            return Err("Unexpected response length");
        }
        let mut rest = data;
        self.0
            .iter()
            .map(|f| {
                let (bytes, tail) = rest.split_at(f.len);
                rest = tail;
                let number = f.decode(bytes)?;
                Ok(format!("{} · {number} {}", f.name, f.unit)
                    .trim_end()
                    .to_owned())
            })
            .collect()
    }
}
