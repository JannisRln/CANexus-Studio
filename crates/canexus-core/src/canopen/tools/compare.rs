//! Compare two explicit device descriptions without reading or writing a device.
//!
//! Candidate changes are not a commissioning script. Matching scalar metadata
//! does not prove device identity, capability, safe ordering or permission.

use crate::canopen::{
    dictionary::{Access, Address, Value},
    eds::{Description, Error as EdsError, Object},
    NodeId,
};

/// A comparison needs one explicitly resolved common node identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// At least one description has no resolved node.
    MissingNode,
    /// Descriptions refer to different nodes.
    NodeMismatch,
}

/// One side of a comparison, preserving missing and invalid values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Selected {
    /// No default or configured value supplied.
    Missing,
    /// Checked scalar value.
    Value(Value),
    /// Unsupported type, kept visible rather than compared as a scalar.
    Unsupported,
    /// Invalid expression or declared limits.
    Invalid(EdsError),
}

/// Classification of a change; only Candidate is a scalar write candidate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Address exists only in the target description.
    Added,
    /// Address exists only in the base description.
    Removed,
    /// Type, access or PDO eligibility differs.
    MetadataMismatch,
    /// At least one side lacks a valid comparable scalar.
    Unresolved,
    /// Wire values match exactly.
    Equal,
    /// Changed value is not readable and writable.
    ReadOnly,
    /// Communication/profile-reserved object; requires a dedicated workflow.
    Communication,
    /// Valid readable/writable application scalar; further authorization needed.
    Candidate,
}

/// A comparison row retaining address, both values and source line numbers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Row {
    /// Object address.
    pub address: Address,
    /// Base selected value, absent when the address is absent.
    pub base: Option<Selected>,
    /// Target selected value, absent when the address is absent.
    pub target: Option<Selected>,
    /// Classification.
    pub kind: Kind,
    /// Base definition line, if present.
    pub base_line: Option<usize>,
    /// Target definition line, if present.
    pub target_line: Option<usize>,
}

fn selected(description: &Description, object: &Object, node: NodeId) -> Selected {
    if object.entry().is_none() {
        return Selected::Unsupported;
    }
    let Some(property) = object.effective(description.format()) else {
        return Selected::Missing;
    };
    match object.checked_value(property, Some(node)) {
        Ok(value) => Selected::Value(value),
        Err(error) => Selected::Invalid(error),
    }
}

fn classify(
    base: Option<&Object>,
    target: Option<&Object>,
    old: Option<Selected>,
    new: Option<Selected>,
    node: NodeId,
) -> Kind {
    let (Some(base), Some(target)) = (base, target) else {
        return if base.is_none() {
            Kind::Added
        } else {
            Kind::Removed
        };
    };
    if base.type_code != target.type_code || base.access != target.access || base.pdo != target.pdo
    {
        return Kind::MetadataMismatch;
    }
    let (Some(Selected::Value(old)), Some(Selected::Value(new))) = (old, new) else {
        return Kind::Unresolved;
    };
    if old == new {
        return Kind::Equal;
    }
    if target.access != Access::ReadWrite {
        return Kind::ReadOnly;
    }
    // A changed communication, profile or reserved object is never a generic
    // write candidate. Store/restore commands, PDO mapping and NMT-related
    // settings require separate stateful workflows. Only manufacturer-specific
    // application objects are considered here.
    if !(0x2000..=0x5fff).contains(&target.address.index) {
        return Kind::Communication;
    }
    // Require the new value to satisfy both descriptions' declared limits.
    // Re-evaluate the exact target expression using the base constraints.
    // The target selected value was already checked; the base metadata must
    // also permit it. Metadata compatibility is not a device identity check.
    let expression = match new {
        Value::Boolean(v) => u8::from(v).to_string(),
        Value::Signed(v) => v.to_string(),
        Value::Unsigned(v) => v.to_string(),
        Value::Real32Bits(v) => f32::from_bits(v).to_string(),
        Value::Real64Bits(v) => f64::from_bits(v).to_string(),
    };
    if base.checked_value(
        &crate::canopen::eds::Property {
            value: expression,
            line: target.line,
        },
        Some(node),
    ) != Ok(new)
    {
        return Kind::Unresolved;
    }
    Kind::Candidate
}

/// Compares in ascending address order with no intermediate address set.
/// Returned rows are streamed; the only per-candidate allocation is a short
/// scalar expression for validating both descriptions' limits.
pub fn rows<'a>(
    base: &'a Description,
    target: &'a Description,
) -> Result<impl Iterator<Item = Row> + 'a, Error> {
    let node = base.node().ok_or(Error::MissingNode)?;
    if target.node().ok_or(Error::MissingNode)? != node {
        return Err(Error::NodeMismatch);
    }
    let mut left = base.objects().peekable();
    let mut right = target.objects().peekable();
    Ok(std::iter::from_fn(move || {
        let (a, b) = match (left.peek(), right.peek()) {
            (None, None) => return None,
            (Some(_), None) => (left.next(), None),
            (None, Some(_)) => (None, right.next()),
            (Some(a), Some(b)) => match a.address.cmp(&b.address) {
                std::cmp::Ordering::Less => (left.next(), None),
                std::cmp::Ordering::Greater => (None, right.next()),
                std::cmp::Ordering::Equal => (left.next(), right.next()),
            },
        };
        let address = a.or(b)?.address;
        let old = a.map(|object| selected(base, object, node));
        let new = b.map(|object| selected(target, object, node));
        Some(Row {
            address,
            base: old,
            target: new,
            kind: classify(a, b, old, new, node),
            base_line: a.map(|object| object.line),
            target_line: b.map(|object| object.line),
        })
    }))
}
