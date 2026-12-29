//! Places of the values and axes in a curve or map that is stored together
//! with its axes (`STD_AXIS`).

use a2lfile::{
    AddrType, AxisDescr, AxisDescrAttribute, Characteristic, CharacteristicType, DataType,
    DataTypeSize, IndexMode, IndexOrder, Module, RecordLayout,
};

use super::{differences, scale, stored_limits, Part, Values};
use crate::xcp::scalar::{ScalarType, Width};

/// The values, and the points of the first and second axis if they are in
/// the record.
pub(super) type Parts = (Part, [Option<Part>; 2]);

#[derive(Clone, Copy)]
enum Role {
    Values,
    Axis(usize),
    Other,
}

struct Component {
    position: u16,
    kind: DataType,
    count: usize,
    role: Role,
}

/// The parts of a curve or map with at least one axis in its record. `None`
/// if the layout is not one of plain numbers in rising order.
///
/// Every part has its full length and starts at the next multiple of its
/// alignment, like the members of a structure. The caller has to compare the
/// places with the firmware.
pub(super) fn parts(module: &Module, item: &Characteristic) -> Option<Parts> {
    let axes = match item.characteristic_type {
        CharacteristicType::Curve => &item.axis_descr[..],
        CharacteristicType::Map if item.axis_descr.len() == 2 => &item.axis_descr[..],
        _ => return None,
    };
    let inside = |axis: &AxisDescr| axis.attribute == AxisDescrAttribute::StdAxis;
    if axes.len() > 2 || !axes.iter().any(inside) || item.bit_mask.is_some() {
        return None;
    }
    let layout = module.record_layout.get(&item.deposit)?;
    let values = layout.fnc_values.as_ref()?;
    if values.address_type != AddrType::Direct
        || !matches!(values.index_mode, IndexMode::RowDir | IndexMode::ColumnDir)
    {
        return None;
    }
    let mut components = others(layout)?;
    let mut length = 1_usize;
    let places = [
        (&layout.axis_pts_x, &layout.fix_no_axis_pts_x),
        (&layout.axis_pts_y, &layout.fix_no_axis_pts_y),
    ];
    for (index, (points, fixed)) in places.into_iter().enumerate() {
        let Some(axis) = axes.get(index) else {
            if points.is_some() {
                return None;
            }
            continue;
        };
        let count = usize::from(match fixed {
            Some(fixed) => fixed.number_of_axis_points,
            None => axis.max_axis_points,
        });
        length = length.checked_mul(count)?;
        match points {
            Some(points)
                if inside(axis)
                    && points.addressing == AddrType::Direct
                    && points.index_incr == IndexOrder::IndexIncr =>
            {
                components.push(Component {
                    position: points.position,
                    kind: points.datatype,
                    count,
                    role: Role::Axis(index),
                });
            }
            None if !inside(axis) => {}
            _ => return None,
        }
    }
    components.push(Component {
        position: values.position,
        kind: values.datatype,
        count: length,
        role: Role::Values,
    });
    components.sort_by_key(|component| component.position);
    let twice = |pair: &[Component]| pair[0].position == pair[1].position;
    if components.windows(2).any(twice) {
        return None;
    }

    let mut end = 0_usize;
    let mut whole = None;
    let mut found = [None, None];
    for component in components {
        let align = usize::from(alignment(module, layout, component.kind));
        let offset = end.checked_next_multiple_of(align.max(1))?;
        end = offset.checked_add(bytes(component.kind).checked_mul(component.count)?)?;
        let part = |values: Values<'_>| {
            Some(Part {
                offset,
                kind: scalar(component.kind)?,
                count: component.count,
                limits: stored_limits(module, &values),
                scale: scale(module, &values),
            })
        };
        match component.role {
            Role::Other => {}
            Role::Values => {
                whole = Some(part(Values {
                    alone: true,
                    conversion: &item.conversion,
                    unit: item.phys_unit.as_ref(),
                    limits: (item.lower_limit, item.upper_limit),
                })?);
            }
            Role::Axis(index) => {
                let axis = &axes[index];
                if !differences(axis.deposit.as_ref()) {
                    found[index] = part(Values {
                        alone: true,
                        conversion: &axis.conversion,
                        unit: axis.phys_unit.as_ref(),
                        limits: (axis.lower_limit, axis.upper_limit),
                    });
                }
            }
        }
    }
    Some((whole?, found))
}

/// The single numbers of a record. `None` if it has parts of another length.
fn others(layout: &RecordLayout) -> Option<Vec<Component>> {
    let longer = layout.axis_pts_z.is_some()
        || layout.axis_pts_4.is_some()
        || layout.axis_pts_5.is_some()
        || layout.axis_rescale_x.is_some()
        || layout.axis_rescale_y.is_some()
        || layout.axis_rescale_z.is_some()
        || layout.axis_rescale_4.is_some()
        || layout.axis_rescale_5.is_some();
    if longer {
        return None;
    }
    let mut found: Vec<(u16, DataType)> = Vec::new();
    macro_rules! add {
        ($($part:ident)*) => {
            $(found.extend(layout.$part.iter().map(|part| (part.position, part.datatype)));)*
        };
    }
    add!(identification rip_addr_w);
    add!(no_axis_pts_x no_axis_pts_y no_axis_pts_z no_axis_pts_4 no_axis_pts_5);
    add!(no_rescale_x no_rescale_y no_rescale_z no_rescale_4 no_rescale_5);
    add!(src_addr_x src_addr_y src_addr_z src_addr_4 src_addr_5);
    add!(rip_addr_x rip_addr_y rip_addr_z rip_addr_4 rip_addr_5);
    add!(shift_op_x shift_op_y shift_op_z shift_op_4 shift_op_5);
    add!(offset_x offset_y offset_z offset_4 offset_5);
    add!(dist_op_x dist_op_y dist_op_z dist_op_4 dist_op_5);
    found.extend(layout.reserved.iter().map(|part| {
        let kind = match part.data_size {
            DataTypeSize::Byte => DataType::Ubyte,
            DataTypeSize::Word => DataType::Uword,
            DataTypeSize::Long => DataType::Ulong,
        };
        (part.position, kind)
    }));
    let component = |(position, kind)| Component {
        position,
        kind,
        count: 1,
        role: Role::Other,
    };
    Some(found.into_iter().map(component).collect())
}

/// The alignment of the layout, else that of the module, else the size.
fn alignment(module: &Module, layout: &RecordLayout, kind: DataType) -> u16 {
    let common = module.mod_common.as_ref();
    macro_rules! border {
        ($field:ident) => {
            layout
                .$field
                .as_ref()
                .or(common.and_then(|common| common.$field.as_ref()))
                .map(|alignment| alignment.alignment_border)
        };
    }
    let given = match kind {
        DataType::Ubyte | DataType::Sbyte => border!(alignment_byte),
        DataType::Uword | DataType::Sword => border!(alignment_word),
        DataType::Ulong | DataType::Slong => border!(alignment_long),
        DataType::AUint64 | DataType::AInt64 => border!(alignment_int64),
        DataType::Float16Ieee => border!(alignment_float16_ieee),
        DataType::Float32Ieee => border!(alignment_float32_ieee),
        DataType::Float64Ieee => border!(alignment_float64_ieee),
    };
    #[allow(clippy::cast_possible_truncation)]
    given.unwrap_or(bytes(kind) as u16)
}

fn bytes(kind: DataType) -> usize {
    match kind {
        DataType::Ubyte | DataType::Sbyte => 1,
        DataType::Uword | DataType::Sword | DataType::Float16Ieee => 2,
        DataType::Ulong | DataType::Slong | DataType::Float32Ieee => 4,
        DataType::AUint64 | DataType::AInt64 | DataType::Float64Ieee => 8,
    }
}

fn scalar(kind: DataType) -> Option<ScalarType> {
    Some(match kind {
        DataType::Ubyte => ScalarType::Unsigned(Width::One),
        DataType::Sbyte => ScalarType::Signed(Width::One),
        DataType::Uword => ScalarType::Unsigned(Width::Two),
        DataType::Sword => ScalarType::Signed(Width::Two),
        DataType::Ulong => ScalarType::Unsigned(Width::Four),
        DataType::Slong => ScalarType::Signed(Width::Four),
        DataType::AUint64 => ScalarType::Unsigned(Width::Eight),
        DataType::AInt64 => ScalarType::Signed(Width::Eight),
        DataType::Float32Ieee => ScalarType::Float32,
        DataType::Float64Ieee => ScalarType::Float64,
        DataType::Float16Ieee => return None,
    })
}
