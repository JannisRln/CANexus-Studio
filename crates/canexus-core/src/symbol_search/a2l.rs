//! A2L (ASAM MCD-2 MC) display text and ECU identity, parsed with `a2lfile`.
//!
//! Only long identifiers, the `MOD_PAR` EPK, the XCP event channels
//! and CAN identifiers (`IF_DATA XCP` › `EVENT`, `XCP_ON_CAN`, read through
//! the file's A2ML) and the limits,
//! conversions, texts and axes of variables are extracted.
//! A2L addresses are never a binding source: symbols are always resolved
//! from the ELF.

mod record;

use std::{collections::BTreeMap, path::Path};

use a2lfile::{
    A2lObjectName, AxisDescr, AxisDescrAttribute, AxisPts, Characteristic, CharacteristicType,
    ConversionType, Deposit, DepositMode, GenericIfData, IndexMode, Measurement, Module, PhysUnit,
    SymbolLink,
};

use crate::xcp::{metadata::Points, scalar::ScalarType};

/// Largest accepted A2L file (including resolved `/include` files are not
/// counted separately; the parser reads them itself).
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 250_000;
const MAX_NAME: usize = 512;
const MAX_DESCRIPTION: usize = 4096;

/// EPK declared in `MOD_PAR` (`ADDR_EPK` and `EPK`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Epk {
    /// First `ADDR_EPK` address, if declared.
    pub address: Option<u32>,
    /// The `EPK` string, if declared.
    pub text: Option<String>,
}

/// Most event channels taken from one A2L file.
pub const MAX_EVENTS: usize = 256;

/// One XCP event channel (`IF_DATA XCP` › `EVENT`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    /// `EVENT_CHANNEL_NUMBER`.
    pub number: u16,
    /// `EVENT_CHANNEL_NAME`.
    pub name: String,
    /// `EVENT_CHANNEL_SHORT_NAME`, if declared.
    pub short_name: Option<String>,
    /// Cycle as (`EVENT_CHANNEL_TIME_CYCLE`, `EVENT_CHANNEL_TIME_UNIT`);
    /// a cycle of 0 means the event is not cyclic.
    pub cycle: Option<(u8, u8)>,
}

impl Event {
    /// Cycle period in nanoseconds, for cyclic events with a known unit
    /// (XCP time unit codes 0 = 1 ns … 9 = 1 s).
    #[must_use]
    pub fn period_ns(&self) -> Option<u64> {
        let (cycle, unit) = self.cycle?;
        (cycle != 0 && unit <= 9).then(|| u64::from(cycle) * 10_u64.pow(u32::from(unit)))
    }
}

/// Most CAN routes taken from one A2L file.
pub const MAX_ROUTES: usize = 64;

/// How the ECU is reached with XCP on CAN (`IF_DATA XCP` › `XCP_ON_CAN`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanRoute {
    /// `TRANSPORT_LAYER_INSTANCE`, if declared.
    pub name: Option<String>,
    /// `CAN_ID_MASTER` without its flags: requests to the ECU.
    pub master: u32,
    /// `CAN_ID_SLAVE` without its flags: answers of the ECU.
    pub slave: u32,
    /// Both identifiers have 29 bits.
    pub extended: bool,
    /// `BAUDRATE` in bit/s, if declared.
    pub bitrate: Option<u32>,
    /// The route uses CAN FD frames.
    pub fd: bool,
}

/// Why the limits of a parameter are not used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoLimits {
    /// The file gives none: no numbers in order, or 0 for both.
    None,
    /// The file calculates the value with a formula, a table that rises and falls
    /// or a function that is neither linear nor a reciprocal, or its
    /// conversion is missing.
    Conversion,
    /// The limits are not those of the whole stored value: text, single bits,
    /// or a curve or map that is stored together with its axes.
    Meaning,
    /// The values stand for texts, see [`Parameter::texts`].
    Texts,
}

/// The physical value of a stored one: `stored * factor + offset`, or
/// `factor / stored + offset`, or from a table.
#[derive(Clone, Debug, PartialEq)]
pub struct Scale {
    /// Used instead of the other numbers.
    pub table: Option<Points>,
    pub reciprocal: bool,
    pub factor: f64,
    pub offset: f64,
    /// Empty if the file names none.
    pub unit: String,
}

impl Scale {
    fn valid(&self) -> bool {
        self.factor.is_finite() && self.factor != 0.0 && self.offset.is_finite()
    }

    fn physical(&self, stored: f64) -> f64 {
        if let Some(table) = &self.table {
            table.physical(stored)
        } else if self.reciprocal {
            self.factor / stored + self.offset
        } else {
            stored * self.factor + self.offset
        }
    }
}

/// Most texts taken for one variable.
pub const MAX_TEXTS: usize = 256;
/// Longest text; the rest is cut.
pub const MAX_TEXT_BYTES: usize = 128;

/// Most points of a fixed axis; longer ones are left out.
pub const MAX_FIXED_POINTS: usize = 1024;

/// An axis whose points are only in the file, in its unit.
#[derive(Clone, Debug, PartialEq)]
pub struct FixedAxis {
    pub points: Vec<f64>,
    /// Empty if the file names none.
    pub unit: String,
}

/// Where the points of an axis are.
#[derive(Clone, Debug, PartialEq)]
pub enum AxisPoints {
    /// The variable of the ECU that holds them.
    Variable(String),
    /// Stored together with the values, see [`Parameter::values`].
    Inside(Part),
    Fixed(FixedAxis),
}

/// Numbers inside a curve or map that is stored together with its axes.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    /// Bytes from the start of the curve or map.
    pub offset: usize,
    pub kind: ScalarType,
    pub count: usize,
    /// As [`Parameter::limits`].
    pub limits: Result<(f64, f64), NoLimits>,
    /// As [`Parameter::scale`].
    pub scale: Option<Scale>,
}

/// Facts of one MEASUREMENT, CHARACTERISTIC or AXIS_PTS.
#[derive(Clone, Debug, PartialEq)]
pub struct Parameter {
    pub name: String,
    /// It is a MEASUREMENT. Its limits are those of the measured value.
    pub measured: bool,
    /// The variable from `SYMBOL_LINK`, if the parameter starts there.
    pub symbol: Option<String>,
    /// Lowest and highest value as it is stored in the ECU. Infinite for a
    /// physical limit that no stored value of a reciprocal has.
    pub limits: Result<(f64, f64), NoLimits>,
    /// `None` if the whole stored value has another conversion or none.
    pub scale: Option<Scale>,
    /// Texts of stored values (`TAB_VERB`), ascending by value. `None` if
    /// there are none or too many.
    pub texts: Option<Vec<(i64, String)>>,
    /// The values of a curve or map that is stored together with an axis,
    /// if the record layout is one whose places are known.
    pub values: Option<Part>,
    /// The points of the columns and of the rows of a curve or map. Columns and rows are those of the declaration
    /// `map[rows][columns]`.
    pub axes: [Option<AxisPoints>; 2],
    /// Measured variables that choose the place on these axes, in the same
    /// order.
    pub inputs: [Option<String>; 2],
}

/// Facts the Studio takes from one A2L file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A2l {
    /// Identifier and long identifier of every MEASUREMENT, CHARACTERISTIC
    /// and AXIS_PTS of every module, in module order.
    pub descriptions: Vec<(String, String)>,
    /// EPK of the first module that declares one.
    pub epk: Option<Epk>,
    /// XCP event channels of every module, unique by number, in file order.
    pub events: Vec<Event>,
    /// Different CAN routes of every module, in file order.
    pub routes: Vec<CanRoute>,
    /// Facts of every CHARACTERISTIC, AXIS_PTS and MEASUREMENT, in module
    /// order.
    pub parameters: Vec<Parameter>,
}

/// Loads an A2L file. The parser detects UTF-8/16/32 and ISO 8859-1 and
/// resolves `/include` relative to the file. Parsing is lenient: warnings
/// are ignored, structural errors fail the whole file.
pub fn load(path: &Path) -> Result<A2l, String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_BYTES {
        return Err(format!("A2L exceeds {} MiB", MAX_BYTES >> 20));
    }
    let (file, _warnings) = a2lfile::load(path, None, false).map_err(|e| e.to_string())?;
    extract(&file)
}

/// Parses A2L text. `/include` directives are resolved against the process
/// directory, so use [`load`] for files.
pub fn parse(text: &str) -> Result<A2l, String> {
    if text.len() as u64 > MAX_BYTES {
        return Err(format!("A2L exceeds {} MiB", MAX_BYTES >> 20));
    }
    let (file, _warnings) =
        a2lfile::load_from_string(text, None, false).map_err(|e| e.to_string())?;
    extract(&file)
}

fn extract(file: &a2lfile::A2lFile) -> Result<A2l, String> {
    let mut result = A2l::default();
    for module in &file.project.module {
        let entries = module
            .measurement
            .iter()
            .map(|m| (m.get_name(), m.long_identifier.as_str()))
            .chain(
                module
                    .characteristic
                    .iter()
                    .map(|c| (c.get_name(), c.long_identifier.as_str())),
            )
            .chain(
                module
                    .axis_pts
                    .iter()
                    .map(|a| (a.get_name(), a.long_identifier.as_str())),
            );
        for (name, description) in entries {
            if result.descriptions.len() >= MAX_ENTRIES {
                return Err("A2L entry limit exceeded".into());
            }
            if name.len() > MAX_NAME || description.len() > MAX_DESCRIPTION {
                return Err(format!("A2L name or description too long: {name:.64}"));
            }
            result
                .descriptions
                .push((name.to_owned(), description.to_owned()));
        }
        // Bounded by the entries above.
        result
            .parameters
            .extend(module.characteristic.iter().map(|item| {
                parameter(
                    module,
                    item.get_name(),
                    item.symbol_link.as_ref(),
                    item.into(),
                )
                .with_axes(axes(module, item))
                .with_parts(module, item)
            }));
        result.parameters.extend(module.axis_pts.iter().map(|item| {
            parameter(
                module,
                item.get_name(),
                item.symbol_link.as_ref(),
                item.into(),
            )
        }));
        result
            .parameters
            .extend(module.measurement.iter().map(|item| Parameter {
                measured: true,
                ..parameter(
                    module,
                    item.get_name(),
                    item.symbol_link.as_ref(),
                    item.into(),
                )
            }));
        for if_data in &module.if_data {
            if let Some(items) = &if_data.ifdata_items {
                collect(items, &mut result)?;
            }
        }
        if result.epk.is_none() {
            if let Some(mod_par) = &module.mod_par {
                let address = mod_par.addr_epk.first().map(|a| a.address);
                let text = mod_par.epk.as_ref().map(|e| e.identifier.clone());
                if address.is_some() || text.is_some() {
                    result.epk = Some(Epk { address, text });
                }
            }
        }
    }
    Ok(result)
}

/// What the file says about the values of a variable.
struct Values<'a> {
    /// It holds only values that have these limits and this conversion.
    alone: bool,
    conversion: &'a str,
    unit: Option<&'a PhysUnit>,
    limits: (f64, f64),
}

impl<'a> From<&'a Characteristic> for Values<'a> {
    fn from(item: &'a Characteristic) -> Self {
        let alone = match item.characteristic_type {
            CharacteristicType::Value | CharacteristicType::ValBlk => true,
            CharacteristicType::Ascii => false,
            // Other axes lie between the values.
            _ => item.axis_descr.iter().all(|axis| {
                matches!(
                    axis.attribute,
                    AxisDescrAttribute::ComAxis | AxisDescrAttribute::FixAxis
                )
            }),
        };
        Self {
            alone: alone && item.bit_mask.is_none(),
            conversion: &item.conversion,
            unit: item.phys_unit.as_ref(),
            limits: (item.lower_limit, item.upper_limit),
        }
    }
}

impl<'a> From<&'a AxisPts> for Values<'a> {
    fn from(item: &'a AxisPts) -> Self {
        Self {
            alone: !differences(item.deposit.as_ref()),
            conversion: &item.conversion,
            unit: item.phys_unit.as_ref(),
            limits: (item.lower_limit, item.upper_limit),
        }
    }
}

impl<'a> From<&'a Measurement> for Values<'a> {
    fn from(item: &'a Measurement) -> Self {
        Self {
            alone: item.bit_mask.is_none(),
            conversion: &item.conversion,
            unit: item.phys_unit.as_ref(),
            limits: (item.lower_limit, item.upper_limit),
        }
    }
}

/// Whether an axis holds the distances of its points.
fn differences(deposit: Option<&Deposit>) -> bool {
    deposit.is_some_and(|deposit| deposit.mode == DepositMode::Difference)
}

/// The variable a link names, if the object starts there.
fn start_of(link: Option<&SymbolLink>) -> Option<&str> {
    link.filter(|link| link.offset == 0 && link.symbol_name.len() <= MAX_NAME)
        .map(|link| link.symbol_name.as_str())
}

fn parameter(
    module: &Module,
    name: &str,
    link: Option<&SymbolLink>,
    values: Values<'_>,
) -> Parameter {
    let texts = texts(module, &values);
    let limits = match stored_limits(module, &values) {
        Err(NoLimits::Conversion) if texts.is_some() => Err(NoLimits::Texts),
        limits => limits,
    };
    Parameter {
        name: name.to_owned(),
        measured: false,
        symbol: start_of(link).map(str::to_owned),
        limits,
        scale: scale(module, &values),
        texts,
        values: None,
        axes: [None, None],
        inputs: [None, None],
    }
}

impl Parameter {
    fn with_axes(self, (axes, inputs): (Axes, [Option<String>; 2])) -> Self {
        Self {
            axes,
            inputs,
            ..self
        }
    }

    /// Adds the values and axes that are stored together.
    fn with_parts(mut self, module: &Module, item: &Characteristic) -> Self {
        let Some((values, [x, y])) = record::parts(module, item) else {
            return self;
        };
        self.values = Some(values);
        for (axis, inside) in self.axes.iter_mut().zip(ordered(module, item, x, y)) {
            if axis.is_none() {
                *axis = inside.map(AxisPoints::Inside);
            }
        }
        self
    }
}

type Axes = [Option<AxisPoints>; 2];

/// The points of an axis that the ECU does not store.
fn fixed(module: &Module, axis: &AxisDescr) -> Option<AxisPoints> {
    let count = |count: u16| (0..count).map(f64::from);
    let stored: Vec<f64> = if let Some(list) = &axis.fix_axis_par_list {
        list.axis_pts_value_list.clone()
    } else if let Some(steps) = &axis.fix_axis_par_dist {
        count(steps.number_apo)
            .map(|index| steps.offset + index * steps.distance)
            .collect()
    } else {
        let steps = axis.fix_axis_par.as_ref()?;
        count(steps.number_apo)
            .map(|index| steps.offset + index * steps.shift.exp2())
            .collect()
    };
    if stored.is_empty() || stored.len() > MAX_FIXED_POINTS {
        return None;
    }
    let values = Values {
        alone: true,
        conversion: &axis.conversion,
        unit: axis.phys_unit.as_ref(),
        limits: (axis.lower_limit, axis.upper_limit),
    };
    let scale = scale(module, &values)?;
    let points: Option<Vec<f64>> = stored
        .into_iter()
        // 3 * 0.1 is 0.3 and not 0.30000000000000004.
        .map(|value| {
            let physical = scale.physical(value);
            let rounded: f64 = format!("{physical:.12e}").parse().ok()?;
            rounded.is_finite().then_some(rounded)
        })
        .collect();
    Some(AxisPoints::Fixed(FixedAxis {
        points: points?,
        unit: scale.unit,
    }))
}

/// The points and the input quantities of the axes, for the columns and rows
/// of the array.
fn axes(module: &Module, item: &Characteristic) -> (Axes, [Option<String>; 2]) {
    let points = |axis: Option<&AxisDescr>| {
        let axis = axis?;
        match axis.attribute {
            AxisDescrAttribute::ComAxis => {}
            AxisDescrAttribute::FixAxis => return fixed(module, axis),
            _ => return None,
        }
        let points = module
            .axis_pts
            .get(&axis.axis_pts_ref.as_ref()?.axis_points)?;
        let absolute = !differences(axis.deposit.as_ref()) && !differences(points.deposit.as_ref());
        absolute.then(|| {
            let name = start_of(points.symbol_link.as_ref()).unwrap_or(points.get_name());
            AxisPoints::Variable(name.to_owned())
        })
    };
    let input = |axis: Option<&AxisDescr>| {
        let input = module.measurement.get(&axis?.input_quantity)?;
        // A symbol that is not the whole variable has no name here.
        match &input.symbol_link {
            Some(link) => start_of(Some(link)).map(str::to_owned),
            None => Some(input.get_name().to_owned()),
        }
    };
    let (first, second) = (item.axis_descr.first(), item.axis_descr.get(1));
    (
        ordered(module, item, points(first), points(second)),
        ordered(module, item, input(first), input(second)),
    )
}

/// The facts of the x and the y axis for the columns and rows of the array.
fn ordered<T>(
    module: &Module,
    item: &Characteristic,
    x: Option<T>,
    y: Option<T>,
) -> [Option<T>; 2] {
    match item.characteristic_type {
        CharacteristicType::Curve => [x, None],
        CharacteristicType::Map => {
            let order = module
                .record_layout
                .get(&item.deposit)
                .and_then(|layout| layout.fnc_values.as_ref())
                .map(|values| values.index_mode);
            match order {
                // The next value is that of the next x.
                Some(IndexMode::RowDir) => [x, y],
                // The next value is that of the next y.
                Some(IndexMode::ColumnDir) => [y, x],
                _ => [None, None],
            }
        }
        _ => [None, None],
    }
}

/// The conversion a method describes, without the unit.
fn conversion(module: &Module, name: &str) -> Option<Scale> {
    if name == "NO_COMPU_METHOD" {
        return Some(linear(1.0, 0.0));
    }
    let method = module.compu_method.get(name)?;
    let scale = match method.conversion_type {
        ConversionType::Identical => linear(1.0, 0.0),
        // physical = a * stored + b
        ConversionType::Linear => {
            let coeffs = method.coeffs_linear.as_ref()?;
            linear(coeffs.a, coeffs.b)
        }
        // stored = (a x² + b x + c) / (d x² + e x + f) with x = physical
        ConversionType::RatFunc => {
            let c = method.coeffs.as_ref()?;
            if (c.a, c.d) != (0.0, 0.0) {
                return None;
            }
            if c.e == 0.0 {
                // Divided once, so that the inverse of 10 is 0.1.
                let (scale, offset) = (c.b / c.f, c.c / c.f);
                linear(1.0 / scale, -offset / scale)
            } else if c.b == 0.0 {
                Scale {
                    reciprocal: true,
                    ..linear(c.c / c.e, -c.f / c.e)
                }
            } else {
                return None;
            }
        }
        // The file does not say what a value between single points means, so
        // it has none.
        kind @ (ConversionType::TabIntp | ConversionType::TabNointp) => {
            let table = &method.compu_tab_ref.as_ref()?.conversion_table;
            let mut points: Vec<_> = module
                .compu_tab
                .get(table)?
                .tab_entry
                .iter()
                .map(|entry| [entry.in_val, entry.out_val])
                .collect();
            points.sort_by(|a, b| a[0].total_cmp(&b[0]));
            let points: Points = points.try_into().ok()?;
            Scale {
                table: Some(points.single(kind == ConversionType::TabNointp)),
                ..linear(1.0, 0.0)
            }
        }
        _ => return None,
    };
    scale.valid().then_some(scale)
}

fn linear(factor: f64, offset: f64) -> Scale {
    Scale {
        table: None,
        reciprocal: false,
        factor,
        // No negative zero.
        offset: offset + 0.0,
        unit: String::new(),
    }
}

fn scale(module: &Module, values: &Values<'_>) -> Option<Scale> {
    if !values.alone {
        return None;
    }
    let method = module.compu_method.get(values.conversion);
    let unit = values
        .unit
        .map(|own| own.unit.as_str())
        .or(method.map(|method| method.unit.as_str()))
        .unwrap_or_default()
        .trim();
    Some(Scale {
        unit: unit.to_owned(),
        ..conversion(module, values.conversion)?
    })
}

/// The texts of the stored values. A range gives its text to every whole
/// number in it; numbers with decimals are left out.
fn texts(module: &Module, values: &Values<'_>) -> Option<Vec<(i64, String)>> {
    /// Up to here every whole number is an exact `f64`.
    const EXACT: f64 = 9_007_199_254_740_992.0;
    if !values.alone {
        return None;
    }
    let method = module.compu_method.get(values.conversion)?;
    if method.conversion_type != ConversionType::TabVerb {
        return None;
    }
    let table = &method.compu_tab_ref.as_ref()?.conversion_table;
    let ranges: Vec<(f64, f64, &str)> = match module.compu_vtab.get(table) {
        Some(table) => table
            .value_pairs
            .iter()
            .map(|pair| (pair.in_val, pair.in_val, pair.out_val.as_str()))
            .collect(),
        None => module
            .compu_vtab_range
            .get(table)?
            .value_triples
            .iter()
            .map(|range| (range.in_val_min, range.in_val_max, range.out_val.as_str()))
            .collect(),
    };
    let mut texts = BTreeMap::new();
    for (min, max, text) in ranges {
        let text = one_line(text);
        if text.is_empty() || !(min.abs() <= EXACT && max.abs() <= EXACT) {
            continue;
        }
        #[allow(clippy::cast_possible_truncation)]
        let (min, max) = (min.ceil() as i64, max.floor() as i64);
        if max.saturating_sub(min) >= MAX_TEXTS as i64 {
            return None;
        }
        for value in min..=max {
            texts.entry(value).or_insert_with(|| text.clone());
        }
        if texts.len() > MAX_TEXTS {
            return None;
        }
    }
    (!texts.is_empty()).then(|| texts.into_iter().collect())
}

/// The text without control characters, not longer than [`MAX_TEXT_BYTES`].
fn one_line(text: &str) -> String {
    let mut line = text.trim().replace(char::is_control, " ");
    line.truncate(line.floor_char_boundary(MAX_TEXT_BYTES));
    line
}

/// The limits of a parameter as stored values. The file gives them for the
/// physical value.
fn stored_limits(module: &Module, values: &Values<'_>) -> Result<(f64, f64), NoLimits> {
    if !values.alone {
        return Err(NoLimits::Meaning);
    }
    let (lower, upper) = values.limits;
    if !(lower.is_finite() && upper.is_finite() && lower <= upper) || (lower, upper) == (0.0, 0.0) {
        return Err(NoLimits::None);
    }
    let scale = conversion(module, values.conversion).ok_or(NoLimits::Conversion)?;
    let whole = |value: f64| {
        // 100 with a factor of 0.1 is 1000, not 999.999...
        let whole = value.round();
        if (value - whole).abs() <= whole.abs().max(1.0) * 1e-9 {
            whole
        } else {
            value
        }
    };
    if let Some(table) = &scale.table {
        // Values outside the table have no physical one that is allowed.
        let range = table.stored_range(lower, upper);
        let [min, max] = range.ok_or(NoLimits::Conversion)?;
        return Ok((whole(min), whole(max)));
    }
    let stored = |value: f64| {
        let part = value - scale.offset;
        whole(if scale.reciprocal {
            scale.factor / part
        } else {
            part / scale.factor
        })
    };
    let (mut a, mut b) = (stored(lower), stored(upper));
    if scale.reciprocal {
        // Between the limits is no value around 0, or it is all of them.
        if lower < scale.offset && upper > scale.offset {
            return Err(NoLimits::Conversion);
        }
        // The offset itself has no stored value. The other limit says on
        // which side of 0 the stored values are.
        if lower == scale.offset {
            a = f64::INFINITY.copysign(b);
        }
        if upper == scale.offset {
            b = f64::INFINITY.copysign(a);
        }
        if a.is_infinite() && b.is_infinite() {
            return Err(NoLimits::Conversion);
        }
    } else if !(a.is_finite() && b.is_finite()) {
        return Err(NoLimits::Conversion);
    }
    if a.is_nan() || b.is_nan() {
        return Err(NoLimits::Conversion);
    }
    Ok((a.min(b), a.max(b)))
}

/// A scalar leaf of a generic IF_DATA item, in declaration order.
enum Leaf<'a> {
    Text(&'a str),
    Number(i64),
    Enum,
}

fn leaves<'a>(data: &'a GenericIfData, out: &mut Vec<Leaf<'a>>) {
    match data {
        GenericIfData::Char(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::Int(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::Long(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::Int64(_, (v, _)) => out.push(Leaf::Number(*v)),
        GenericIfData::UChar(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::UInt(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::ULong(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::UInt64(_, (v, _)) => {
            out.push(Leaf::Number(i64::try_from(*v).unwrap_or(-1)));
        }
        GenericIfData::String(_, text) => out.push(Leaf::Text(text)),
        GenericIfData::EnumItem(..) => out.push(Leaf::Enum),
        GenericIfData::Struct(_, _, items)
        | GenericIfData::Sequence(items)
        | GenericIfData::Block { items, .. } => {
            for item in items {
                leaves(item, out);
            }
        }
        // Optional tagged parts (e.g. COMPLEMENTARY_BYPASS_EVENT_CHANNEL)
        // follow the fixed fields and are not read.
        _ => {}
    }
}

/// Reads one EVENT: name, short name, number, type, MAX_DAQ_LIST, cycle,
/// unit, priority. Pre-1.3 layouts without a short name are accepted.
fn event(data: &GenericIfData) -> Option<Event> {
    let mut fields = Vec::new();
    leaves(data, &mut fields);
    let mut fields = fields.into_iter();
    let Some(Leaf::Text(name)) = fields.next() else {
        return None;
    };
    let (short_name, number) = match fields.next()? {
        Leaf::Text(short) => match fields.next()? {
            Leaf::Number(number) => (Some(short), number),
            _ => return None,
        },
        Leaf::Number(number) => (None, number),
        Leaf::Enum => return None,
    };
    let number = u16::try_from(number).ok()?;
    let rest: Vec<i64> = fields
        .skip_while(|leaf| !matches!(leaf, Leaf::Enum))
        .skip(1)
        .filter_map(|leaf| match leaf {
            Leaf::Number(value) => Some(value),
            _ => None,
        })
        .collect();
    // MAX_DAQ_LIST, TIME_CYCLE, TIME_UNIT.
    let cycle = match rest.as_slice() {
        [_, cycle, unit, ..] => Some((u8::try_from(*cycle).ok()?, u8::try_from(*unit).ok()?)),
        _ => None,
    };
    let text = |value: &str| {
        (!value.is_empty() && value.len() <= MAX_NAME && !value.chars().any(char::is_control))
            .then(|| value.to_owned())
    };
    Some(Event {
        number,
        name: text(name)?,
        short_name: short_name.and_then(text),
        cycle,
    })
}

/// The first leaf behind `tag` below a generic IF_DATA item.
fn tagged<'a>(data: &'a GenericIfData, tag: &str) -> Option<Leaf<'a>> {
    match data {
        GenericIfData::TaggedStruct(tags) | GenericIfData::TaggedUnion(tags) => {
            if let Some(item) = tags.get(tag).and_then(|items| items.first()) {
                let mut found = Vec::new();
                leaves(&item.data, &mut found);
                return found.into_iter().next();
            }
            let mut inner = tags.values().flatten();
            inner.find_map(|item| tagged(&item.data, tag))
        }
        GenericIfData::Struct(_, _, items)
        | GenericIfData::Sequence(items)
        | GenericIfData::Array(items)
        | GenericIfData::Block { items, .. } => items.iter().find_map(|item| tagged(item, tag)),
        _ => None,
    }
}

/// Whether `tag` stands below a generic IF_DATA item, also without a value.
fn has_tag(data: &GenericIfData, tag: &str) -> bool {
    match data {
        GenericIfData::TaggedStruct(tags) | GenericIfData::TaggedUnion(tags) => {
            tags.contains_key(tag) || tags.values().flatten().any(|item| has_tag(&item.data, tag))
        }
        GenericIfData::Struct(_, _, items)
        | GenericIfData::Sequence(items)
        | GenericIfData::Array(items)
        | GenericIfData::Block { items, .. } => items.iter().any(|item| has_tag(item, tag)),
        _ => false,
    }
}

/// Reads one `XCP_ON_CAN`; `None` without two usable identifiers.
fn route(data: &GenericIfData) -> Option<CanRoute> {
    /// Bit 31 of an identifier: 29 bits. Bit 30: a CAN FD frame.
    const EXTENDED: u32 = 1 << 31;
    const FD: u32 = 1 << 30;
    let number = |tag| match tagged(data, tag) {
        Some(Leaf::Number(value)) => u32::try_from(value).ok(),
        _ => None,
    };
    let id = |tag| {
        let stored = number(tag)?;
        let id = stored & !(EXTENDED | FD);
        let extended = stored & EXTENDED != 0 || id > 0x7ff;
        (id <= 0x1fff_ffff).then_some((id, extended, stored & FD != 0))
    };
    let (master, extended, master_fd) = id("CAN_ID_MASTER")?;
    let (slave, slave_extended, slave_fd) = id("CAN_ID_SLAVE")?;
    if master == slave || extended != slave_extended {
        return None;
    }
    let name = match tagged(data, "TRANSPORT_LAYER_INSTANCE") {
        Some(Leaf::Text(name)) if name.len() <= MAX_NAME => Some(name.trim()),
        _ => None,
    };
    Some(CanRoute {
        name: name
            .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
            .map(str::to_owned),
        master,
        slave,
        extended,
        bitrate: number("BAUDRATE").filter(|bitrate| *bitrate > 0),
        fd: master_fd || slave_fd || has_tag(data, "CAN_FD"),
    })
}

/// Finds every `EVENT` and `XCP_ON_CAN` block below a generic IF_DATA item.
fn collect(data: &GenericIfData, result: &mut A2l) -> Result<(), String> {
    match data {
        GenericIfData::TaggedStruct(tags) | GenericIfData::TaggedUnion(tags) => {
            let mut tagged: Vec<_> = tags.iter().collect();
            // HashMap order is arbitrary; keep the file order of items.
            tagged.sort_by_key(|(_, items)| items.first().map_or(0, |item| item.line));
            for (tag, items) in tagged {
                for item in items {
                    if tag == "EVENT" {
                        if let Some(event) = event(&item.data) {
                            let events = &mut result.events;
                            if events.len() >= MAX_EVENTS {
                                return Err("A2L event limit exceeded".into());
                            }
                            if events.iter().all(|other| other.number != event.number) {
                                events.push(event);
                            }
                        }
                        continue;
                    }
                    if tag == "XCP_ON_CAN" {
                        let routes = &mut result.routes;
                        if let Some(route) = route(&item.data) {
                            if routes.len() < MAX_ROUTES && !routes.contains(&route) {
                                routes.push(route);
                            }
                        }
                    }
                    // A transport can have event channels of its own.
                    collect(&item.data, result)?;
                }
            }
        }
        GenericIfData::Struct(_, _, items)
        | GenericIfData::Sequence(items)
        | GenericIfData::Array(items)
        | GenericIfData::Block { items, .. } => {
            for item in items {
                collect(item, result)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xcp::scalar::Width;

    const MODULE: &str = r#"ASAP2_VERSION 1 71
/begin PROJECT p ""
  /begin MODULE m ""
    /begin MOD_PAR ""
      ADDR_EPK 0x80800228
      EPK "54/1/DEMO//V01///"
    /end MOD_PAR
    /* /begin MEASUREMENT fake "no" */
    /begin MEASUREMENT Engine.rpm "Drehzahl \"Soll\" // Δ" UWORD NO_COMPU_METHOD 0 0 0 8000
    /end MEASUREMENT
    /begin CHARACTERISTIC power "power max" VALUE 0x1000 RL 0 NO_COMPU_METHOD 0 100
    /end CHARACTERISTIC
  /end MODULE
/end PROJECT
"#;

    const XCP: &str = r#"ASAP2_VERSION 1 71
/begin PROJECT p ""
  /begin MODULE m ""
    /begin A2ML
      block "IF_DATA" taggedunion if_data {
        "XCP" struct {
          taggedstruct {
            block "DAQ" struct {
              enum { "STATIC" = 0, "DYNAMIC" = 1 };
              taggedstruct {
                (block "EVENT" struct {
                  char[101];
                  char[9];
                  uint;
                  enum { "DAQ" = 1, "STIM" = 2, "DAQ_STIM" = 3 };
                  uchar;
                  uchar;
                  uchar;
                  uchar;
                })*;
              };
            };
          };
        };
      };
    /end A2ML
    /begin IF_DATA XCP
      /begin DAQ
        DYNAMIC
        /begin EVENT
          "100ms time synchronous" "100_ms" 0 DAQ 1 100 6 5
        /end EVENT
        /begin EVENT
          "10ms time synchronous" "10_ms" 1 DAQ 1 10 6 4
        /end EVENT
        /begin EVENT
          "crank angle" "crank" 7 DAQ 1 0 0 3
        /end EVENT
      /end DAQ
    /end IF_DATA
  /end MODULE
/end PROJECT
"#;

    #[test]
    fn limits_are_those_of_the_stored_value() {
        let text = r#"ASAP2_VERSION 1 71
/begin PROJECT p ""
  /begin MODULE m ""
    /begin COMPU_METHOD tenth "" RAT_FUNC "%5.1" "V" COEFFS 0 10 0 0 0 1 /end COMPU_METHOD
    /begin COMPU_METHOD temp "" LINEAR "%5.1" "C" COEFFS_LINEAR 0.1 -40 /end COMPU_METHOD
    /begin COMPU_METHOD down "" LINEAR "%5.1" "" COEFFS_LINEAR -2 0 /end COMPU_METHOD
    /begin COMPU_METHOD same "" IDENTICAL "%5.1" "" /end COMPU_METHOD
    /begin COMPU_METHOD flat "" LINEAR "%5.1" "" COEFFS_LINEAR 0 1 /end COMPU_METHOD
    /begin COMPU_METHOD curved "" RAT_FUNC "%5.1" "" COEFFS 1 1 0 0 0 1 /end COMPU_METHOD
    /begin COMPU_METHOD table "" TAB_VERB "%5.1" "" COMPU_TAB_REF t /end COMPU_METHOD
    /begin COMPU_METHOD period "" RAT_FUNC "%5.1" "rpm" COEFFS 0 0 60000000 0 1 0 /end COMPU_METHOD
    /begin COMPU_METHOD shifted "" RAT_FUNC "%5.1" "" COEFFS 0 2 1 0 1 0 /end COMPU_METHOD
    /begin COMPU_METHOD sensor "" TAB_INTP "%5.1" "C" COMPU_TAB_REF sensor /end COMPU_METHOD
    /begin COMPU_TAB sensor "" TAB_INTP 3 0 150 200 50 1000 -40 DEFAULT_VALUE_NUMERIC 0 /end COMPU_TAB
    /begin COMPU_METHOD turns "" TAB_INTP "%5.1" "C" COMPU_TAB_REF turns /end COMPU_METHOD
    /begin COMPU_TAB turns "" TAB_INTP 3 0 1 2 5 10 4 /end COMPU_TAB
    /begin COMPU_METHOD steps "" TAB_NOINTP "%5.1" "C" COMPU_TAB_REF sensor /end COMPU_METHOD
    /begin CHARACTERISTIC plain "" VALUE 0 RL 0 NO_COMPU_METHOD -5 100.5 /end CHARACTERISTIC
    /begin CHARACTERISTIC volt "" VALUE 0 RL 0 tenth 0.3 14.7
      SYMBOL_LINK "cal.volt" 0 /end CHARACTERISTIC
    /begin CHARACTERISTIC warm "" VAL_BLK 0 RL 0 temp -40 215
      SYMBOL_LINK "cal" 4 /end CHARACTERISTIC
    /begin CHARACTERISTIC turned "" VALUE 0 RL 0 down 0 10
      PHYS_UNIT "rpm" /end CHARACTERISTIC
    /begin CHARACTERISTIC same "" VALUE 0 RL 0 same 1 2 /end CHARACTERISTIC
    /begin CHARACTERISTIC flat "" VALUE 0 RL 0 flat 1 2 /end CHARACTERISTIC
    /begin CHARACTERISTIC curved "" VALUE 0 RL 0 curved 1 2 /end CHARACTERISTIC
    /begin CHARACTERISTIC words "" VALUE 0 RL 0 table 1 2 /end CHARACTERISTIC
    /begin CHARACTERISTIC lost "" VALUE 0 RL 0 missing 1 2 /end CHARACTERISTIC
    /begin CHARACTERISTIC unset "" VALUE 0 RL 0 same 0 0 /end CHARACTERISTIC
    /begin CHARACTERISTIC order "" VALUE 0 RL 0 same 2 1 /end CHARACTERISTIC
    /begin CHARACTERISTIC bits "" VALUE 0 RL 0 same 0 1 BIT_MASK 0x4 /end CHARACTERISTIC
    /begin CHARACTERISTIC text "" ASCII 0 RL 0 same 0 255 /end CHARACTERISTIC
    /begin CHARACTERISTIC own "" CURVE 0 RL 0 same 0 9
      /begin AXIS_DESCR STD_AXIS x same 8 0 9 /end AXIS_DESCR /end CHARACTERISTIC
    /begin CHARACTERISTIC shared "" CURVE 0 RL 0 same 0 9
      /begin AXIS_DESCR COM_AXIS x same 8 0 9 AXIS_PTS_REF a /end AXIS_DESCR /end CHARACTERISTIC
    /begin CHARACTERISTIC speed "" VALUE 0 RL 0 period 600 6000 /end CHARACTERISTIC
    /begin CHARACTERISTIC from_0 "" VALUE 0 RL 0 period 0 6000 /end CHARACTERISTIC
    /begin CHARACTERISTIC around_0 "" VALUE 0 RL 0 period -1 6000 /end CHARACTERISTIC
    /begin CHARACTERISTIC shifted "" VALUE 0 RL 0 shifted 1 6000 /end CHARACTERISTIC
    /begin CHARACTERISTIC sensor "" VALUE 0 RL 0 sensor -40 100 /end CHARACTERISTIC
    /begin CHARACTERISTIC beyond "" VALUE 0 RL 0 sensor -100 300 /end CHARACTERISTIC
    /begin CHARACTERISTIC never "" VALUE 0 RL 0 sensor 200 300 /end CHARACTERISTIC
    /begin CHARACTERISTIC turns "" VALUE 0 RL 0 turns 1 4 /end CHARACTERISTIC
    /begin CHARACTERISTIC steps "" VALUE 0 RL 0 steps 0 100 /end CHARACTERISTIC
    /begin CHARACTERISTIC between "" VALUE 0 RL 0 steps 60 100 /end CHARACTERISTIC
  /end MODULE
/end PROJECT
"#;
        let parameters = parse(text).unwrap().parameters;
        let found: Vec<_> = parameters
            .iter()
            .map(|item| (item.name.as_str(), item.limits))
            .collect();
        assert_eq!(
            found,
            [
                ("plain", Ok((-5.0, 100.5))),
                ("volt", Ok((3.0, 147.0))),
                ("warm", Ok((0.0, 2550.0))),
                ("turned", Ok((-5.0, 0.0))),
                ("same", Ok((1.0, 2.0))),
                ("flat", Err(NoLimits::Conversion)),
                ("curved", Err(NoLimits::Conversion)),
                ("words", Err(NoLimits::Conversion)),
                ("lost", Err(NoLimits::Conversion)),
                ("unset", Err(NoLimits::None)),
                ("order", Err(NoLimits::None)),
                ("bits", Err(NoLimits::Meaning)),
                ("text", Err(NoLimits::Meaning)),
                ("own", Err(NoLimits::Meaning)),
                ("shared", Ok((0.0, 9.0))),
                ("speed", Ok((10_000.0, 100_000.0))),
                ("from_0", Ok((10_000.0, f64::INFINITY))),
                ("around_0", Err(NoLimits::Conversion)),
                ("shifted", Err(NoLimits::Conversion)),
                ("sensor", Ok((100.0, 1000.0))),
                ("beyond", Ok((0.0, 1000.0))),
                ("never", Err(NoLimits::Conversion)),
                ("turns", Err(NoLimits::Conversion)),
                ("steps", Ok((200.0, 200.0))),
                ("between", Err(NoLimits::Conversion)),
            ]
        );
        let scales: Vec<_> = parameters
            .iter()
            .filter_map(|item| {
                let scale = item.scale.as_ref()?;
                let numbers = (scale.factor, scale.offset);
                Some((item.name.as_str(), numbers, scale.unit.as_str()))
            })
            .collect();
        assert_eq!(
            scales,
            [
                ("plain", (1.0, 0.0), ""),
                ("volt", (0.1, 0.0), "V"),
                ("warm", (0.1, -40.0), "C"),
                ("turned", (-2.0, 0.0), "rpm"),
                ("same", (1.0, 0.0), ""),
                ("unset", (1.0, 0.0), ""),
                ("order", (1.0, 0.0), ""),
                ("shared", (1.0, 0.0), ""),
                ("speed", (6e7, 0.0), "rpm"),
                ("from_0", (6e7, 0.0), "rpm"),
                ("around_0", (6e7, 0.0), "rpm"),
                ("sensor", (1.0, 0.0), "C"),
                ("beyond", (1.0, 0.0), "C"),
                ("never", (1.0, 0.0), "C"),
                ("steps", (1.0, 0.0), "C"),
                ("between", (1.0, 0.0), "C"),
            ]
        );
        let reciprocal =
            |item: &Parameter| item.scale.as_ref().is_some_and(|scale| scale.reciprocal);
        assert_eq!(parameters.iter().filter(|item| reciprocal(item)).count(), 3);
        let sensor = parameters.iter().find(|item| item.name == "sensor");
        let table = sensor.unwrap().scale.as_ref().unwrap().table.as_ref();
        let points = [[0.0, 150.0], [200.0, 50.0], [1000.0, -40.0]];
        assert_eq!(table.unwrap().as_slice(), points);
        let single = parameters.iter().filter(|item| {
            let table = item.scale.as_ref().and_then(|scale| scale.table.as_ref());
            table.is_some_and(Points::is_single)
        });
        assert_eq!(single.count(), 2);
        assert_eq!(parameters[1].symbol.as_deref(), Some("cal.volt"));
        assert_eq!(parameters[2].symbol, None, "somewhere inside the variable");
    }

    #[test]
    fn a_map_stored_with_its_axes_has_places() {
        let module = |common: &str, layout: &str, mode: &str| {
            let text = format!(
                r#"ASAP2_VERSION 1 71
/begin PROJECT p ""
  /begin MODULE m ""
    {common}
    /begin COMPU_METHOD tenth "" LINEAR "%5.1" "Nm" COEFFS_LINEAR 0.1 0 /end COMPU_METHOD
    /begin RECORD_LAYOUT R
      FNC_VALUES 6 SWORD {mode} DIRECT
      NO_AXIS_PTS_X 1 UBYTE NO_AXIS_PTS_Y 2 UBYTE
      AXIS_PTS_X 3 UWORD INDEX_INCR DIRECT {layout}
    /end RECORD_LAYOUT
    /begin CHARACTERISTIC map "" MAP 0 R 0 tenth 0 100
      /begin AXIS_DESCR STD_AXIS NO_INPUT_QUANTITY NO_COMPU_METHOD 5 0 9000 /end AXIS_DESCR
      /begin AXIS_DESCR STD_AXIS NO_INPUT_QUANTITY tenth 3 0 10 /end AXIS_DESCR
    /end CHARACTERISTIC
    /begin CHARACTERISTIC mixed "" MAP 0 R 0 tenth 0 100
      /begin AXIS_DESCR STD_AXIS NO_INPUT_QUANTITY NO_COMPU_METHOD 5 0 9000 /end AXIS_DESCR
      /begin AXIS_DESCR FIX_AXIS NO_INPUT_QUANTITY NO_COMPU_METHOD 3 0 10
        FIX_AXIS_PAR_DIST 0 1 3 /end AXIS_DESCR
    /end CHARACTERISTIC
  /end MODULE
/end PROJECT
"#
            );
            parse(&text).unwrap().parameters
        };
        let places = |item: &Parameter| {
            let axes = item.axes.each_ref().map(|axis| match axis {
                Some(AxisPoints::Inside(part)) => Some((part.offset, part.count)),
                _ => None,
            });
            let values = item.values.as_ref();
            (values.map(|part| (part.offset, part.count)), axes)
        };
        let y = "AXIS_PTS_Y 4 UBYTE INDEX_INCR DIRECT RESERVED 5 BYTE";
        // 1 + 1, 5 * 2, 3 and 1 bytes; the values start at an even place.
        let found = module("", y, "ROW_DIR");
        let map = &found[0];
        assert_eq!(places(map), (Some((16, 15)), [Some((2, 5)), Some((12, 3))]));
        assert_eq!(
            map.limits,
            Err(NoLimits::Meaning),
            "not of the whole record"
        );
        let values = map.values.as_ref().unwrap();
        assert_eq!(values.kind, ScalarType::Signed(Width::Two));
        assert_eq!(values.limits, Ok((0.0, 1000.0)));
        assert_eq!(values.scale.as_ref().unwrap().unit, "Nm");
        let Some(AxisPoints::Inside(rows)) = &map.axes[1] else {
            panic!("{map:?}");
        };
        assert_eq!(rows.kind, ScalarType::Unsigned(Width::One));
        assert_eq!(rows.limits, Ok((0.0, 100.0)));
        // The layout has a second axis that this map does not have.
        assert_eq!(places(&found[1]), (None, [None, None]));
        // The next value is that of the next y.
        let turned = module("", y, "COLUMN_DIR");
        assert_eq!(places(&turned[0]).1, [Some((12, 3)), Some((2, 5))]);
        // Own alignment: of the module, and that of the layout before it.
        let common = "/begin MOD_COMMON \"\" ALIGNMENT_WORD 4 /end MOD_COMMON";
        let wide = module(common, y, "ROW_DIR");
        assert_eq!(places(&wide[0]).1, [Some((4, 5)), Some((14, 3))]);
        assert_eq!(wide[0].values.as_ref().unwrap().offset, 20);
        let packed = module(common, &format!("{y} ALIGNMENT_WORD 1"), "ROW_DIR");
        assert_eq!(places(&packed[0]).1[0], Some((2, 5)));
        // One axis in the record and one only in the file.
        let one = module("", "RESERVED 5 BYTE", "ROW_DIR");
        assert_eq!(places(&one[0]).0, None);
        assert_eq!(places(&one[1]), (Some((14, 15)), [Some((2, 5)), None]));
        assert!(matches!(one[1].axes[1], Some(AxisPoints::Fixed(_))));
        // Places that depend on the ECU, or two at one place.
        for (layout, mode) in [
            (y, "ALTERNATE_WITH_X"),
            ("AXIS_PTS_Y 4 UBYTE INDEX_DECR DIRECT", "ROW_DIR"),
            ("AXIS_PTS_Y 4 UBYTE INDEX_INCR PLONG", "ROW_DIR"),
            ("AXIS_PTS_Y 3 UBYTE INDEX_INCR DIRECT", "ROW_DIR"),
        ] {
            let found = module("", layout, mode);
            assert_eq!(places(&found[0]), (None, [None, None]), "{layout} {mode}");
        }
    }

    #[test]
    fn axes_belong_to_the_declared_columns_and_rows() {
        let text = r#"ASAP2_VERSION 1 71
/begin PROJECT p ""
  /begin MODULE m ""
    /begin COMPU_METHOD speed "" LINEAR "%5.1" "rpm" COEFFS_LINEAR 0.25 0 /end COMPU_METHOD
    /begin RECORD_LAYOUT rows FNC_VALUES 1 UWORD ROW_DIR DIRECT /end RECORD_LAYOUT
    /begin RECORD_LAYOUT columns FNC_VALUES 1 UWORD COLUMN_DIR DIRECT /end RECORD_LAYOUT
    /begin RECORD_LAYOUT mixed FNC_VALUES 1 UWORD ALTERNATE_WITH_X DIRECT /end RECORD_LAYOUT
    /begin AXIS_PTS n "" 0 NO_INPUT_QUANTITY a 0 speed 8 0 8000
      SYMBOL_LINK "cal.speed_axis" 0 /end AXIS_PTS
    /begin AXIS_PTS load "" 0 NO_INPUT_QUANTITY a 0 NO_COMPU_METHOD 6 0 100 /end AXIS_PTS
    /begin AXIS_PTS steps "" 0 NO_INPUT_QUANTITY a 0 NO_COMPU_METHOD 6 0 100
      DEPOSIT DIFFERENCE /end AXIS_PTS
    /begin MEASUREMENT in_n "" UWORD NO_COMPU_METHOD 0 0 0 9 SYMBOL_LINK "engine.speed" 0 /end MEASUREMENT
    /begin MEASUREMENT in_load "" UBYTE NO_COMPU_METHOD 0 0 0 9 /end MEASUREMENT
    MAPS
  /end MODULE
/end PROJECT
"#;
        let item = |name: &str, kind: &str, layout: &str, axes: &[&str]| {
            let axes: String = axes
                .iter()
                .map(|axis| match *axis {
                    name if name.contains(' ') => {
                        format!("/begin AXIS_DESCR FIX_AXIS q speed 6 0 9 {name} /end AXIS_DESCR\n")
                    }
                    name => format!(
                        "/begin AXIS_DESCR COM_AXIS in_{name} NO_COMPU_METHOD 6 0 9 \
                         AXIS_PTS_REF {name} /end AXIS_DESCR\n"
                    ),
                })
                .collect();
            format!(
                "/begin CHARACTERISTIC {name} \"\" {kind} 0 {layout} 0 NO_COMPU_METHOD 0 9\n\
                 {axes}/end CHARACTERISTIC\n"
            )
        };
        let maps = [
            item("by_row", "MAP", "rows", &["n", "load"]),
            item("by_column", "MAP", "columns", &["n", "load"]),
            item("between", "MAP", "mixed", &["n", "load"]),
            item("unknown", "MAP", "missing", &["n", "load"]),
            item("curve", "CURVE", "columns", &["load"]),
            item("half", "MAP", "rows", &["FIX_AXIS_PAR 40 3 3", "load"]),
            item("lost", "CURVE", "rows", &["missing"]),
            item("distances", "CURVE", "rows", &["steps"]),
            item("block", "VAL_BLK", "rows", &[]),
            item("steps_of", "CURVE", "rows", &["FIX_AXIS_PAR_DIST -4 0.4 4"]),
            item(
                "list",
                "CURVE",
                "rows",
                &["/begin FIX_AXIS_PAR_LIST 4 8 80 /end FIX_AXIS_PAR_LIST PHYS_UNIT \"1/s\""],
            ),
            item("no_points", "CURVE", "rows", &["FIX_AXIS_PAR 0 1 0"]),
            item("too_many", "CURVE", "rows", &["FIX_AXIS_PAR 0 1 2000"]),
        ]
        .concat();
        let parameters = parse(&text.replace("MAPS", &maps)).unwrap().parameters;
        let found: Vec<_> = parameters
            .iter()
            .map(|item| {
                let [columns, rows] = item.axes.each_ref().map(|axis| match axis {
                    Some(AxisPoints::Variable(name)) => Some(name.as_str()),
                    Some(AxisPoints::Inside(_)) => Some("inside"),
                    Some(AxisPoints::Fixed(_)) => Some("fixed"),
                    None => None,
                });
                (item.name.as_str(), columns, rows)
            })
            .collect();
        let speed = Some("cal.speed_axis");
        let load = Some("load");
        assert_eq!(
            found,
            [
                ("by_row", speed, load),
                ("by_column", load, speed),
                ("between", None, None),
                ("unknown", None, None),
                ("curve", load, None),
                ("half", Some("fixed"), load),
                ("lost", None, None),
                ("distances", None, None),
                ("block", None, None),
                ("steps_of", Some("fixed"), None),
                ("list", Some("fixed"), None),
                ("no_points", None, None),
                ("too_many", None, None),
                ("n", None, None),
                ("load", None, None),
                ("steps", None, None),
                ("in_n", None, None),
                ("in_load", None, None),
            ]
        );
        let fixed = |at: usize| match &parameters[at].axes[0] {
            Some(AxisPoints::Fixed(axis)) => (axis.points.clone(), axis.unit.as_str()),
            other => panic!("{other:?}"),
        };
        // In the unit of the conversion, not as the ECU counts.
        assert_eq!(fixed(5), (vec![10.0, 12.0, 14.0], "rpm"));
        assert_eq!(fixed(9), (vec![-1.0, -0.9, -0.8, -0.7], "rpm"));
        assert_eq!(fixed(10), (vec![1.0, 2.0, 20.0], "1/s"));
        // The inputs are ordered like the axes; the others are unknown.
        let input = |at: usize| {
            let [columns, rows] = &parameters[at].inputs;
            (columns.as_deref(), rows.as_deref())
        };
        assert_eq!(input(0), (Some("engine.speed"), Some("in_load")));
        assert_eq!(input(1), (Some("in_load"), Some("engine.speed")));
        assert_eq!(input(2), (None, None));
        assert_eq!(input(4), (Some("in_load"), None));
        assert_eq!(input(6), (None, None));
        // An axis has limits and a conversion like a parameter.
        assert_eq!(parameters[13].limits, Ok((0.0, 32_000.0)));
        assert_eq!(parameters[13].symbol.as_deref(), speed);
        let scale = parameters[13].scale.as_ref().unwrap();
        assert_eq!((scale.factor, scale.unit.as_str()), (0.25, "rpm"));
        assert_eq!(parameters[15].limits, Err(NoLimits::Meaning));
    }

    #[test]
    fn xcp_event_channels_come_from_if_data() {
        let a2l = parse(XCP).unwrap();
        let events: Vec<_> = a2l
            .events
            .iter()
            .map(|event| (event.number, event.name.as_str(), event.period_ns()))
            .collect();
        assert_eq!(
            events,
            [
                (0, "100ms time synchronous", Some(100_000_000)),
                (1, "10ms time synchronous", Some(10_000_000)),
                (7, "crank angle", None),
            ]
        );
        assert_eq!(a2l.events[0].short_name.as_deref(), Some("100_ms"));
    }

    #[test]
    fn can_routes_are_read_from_xcp_on_can() {
        let a2ml = r#"
          block "XCP_ON_CAN" struct {
            struct {
              uint;
              taggedstruct {
                "CAN_ID_BROADCAST" ulong;
                "CAN_ID_MASTER" ulong;
                "CAN_ID_SLAVE" ulong;
                "BAUDRATE" ulong;
                block "CAN_FD" struct { taggedstruct { "MAX_DLC" uint; }; };
              };
            };
            taggedstruct { "TRANSPORT_LAYER_INSTANCE" char[101]; };
          };"#;
        let file = |blocks: &str| {
            let text = XCP
                .replace(
                    "          taggedstruct {\n            block \"DAQ\"",
                    &format!("          taggedstruct {{\n({a2ml}\n)*;\n            block \"DAQ\"")
                        .replace("};\n)*;", "})*;"),
                )
                .replace(
                    "    /end IF_DATA\n",
                    &format!("{blocks}\n    /end IF_DATA\n"),
                );
            parse(&text).unwrap()
        };
        let block = |body: &str| format!("/begin XCP_ON_CAN 0x0100 {body} /end XCP_ON_CAN");
        let route = |name: Option<&str>, master, slave, extended, bitrate, fd| CanRoute {
            name: name.map(str::to_owned),
            master,
            slave,
            extended,
            bitrate,
            fd,
        };
        let standard =
            "CAN_ID_BROADCAST 0x100 CAN_ID_MASTER 0x7F0 CAN_ID_SLAVE 0x7F1 BAUDRATE 500000";
        let extended = "CAN_ID_MASTER 0x98DAF100 CAN_ID_SLAVE 0x98DA00F1 \
                        /begin CAN_FD MAX_DLC 64 /end CAN_FD TRANSPORT_LAYER_INSTANCE \"Bench\"";
        let found = file(&[standard, extended, standard].map(block).join("\n"));
        assert_eq!(
            found.routes,
            [
                route(None, 0x7f0, 0x7f1, false, Some(500_000), false),
                route(Some("Bench"), 0x18da_f100, 0x18da_00f1, true, None, true),
            ]
        );
        assert_eq!(found.events.len(), 3, "the events are still found");
        // Not both, the same or of different kinds.
        for body in [
            "CAN_ID_MASTER 0x7F0",
            "CAN_ID_MASTER 0x7F0 CAN_ID_SLAVE 0x7F0",
            "CAN_ID_MASTER 0x7F0 CAN_ID_SLAVE 0x98DA00F1",
        ] {
            assert_eq!(file(&block(body)).routes, [], "{body}");
        }
    }

    /// Optional local check against a proprietary A2L; never committed.
    #[test]
    #[ignore = "needs CANEXUS_REAL_A2L"]
    fn real_a2l_event_channels() {
        let Ok(path) = std::env::var("CANEXUS_REAL_A2L") else {
            return;
        };
        let a2l = load(Path::new(&path)).unwrap();
        assert!(!a2l.events.is_empty());
        for event in &a2l.events {
            println!("{} {:?} {:?}", event.number, event.name, event.period_ns());
        }
    }

    #[test]
    fn descriptions_and_epk_come_from_the_parsed_module() {
        let a2l = parse(MODULE).unwrap();
        assert_eq!(
            a2l.descriptions,
            vec![
                ("Engine.rpm".into(), "Drehzahl \"Soll\" // Δ".into()),
                ("power".into(), "power max".into()),
            ]
        );
        assert_eq!(
            a2l.epk,
            Some(Epk {
                address: Some(0x8080_0228),
                text: Some("54/1/DEMO//V01///".into()),
            })
        );
    }

    #[test]
    fn malformed_input_returns_no_partial_catalog() {
        for text in [
            "",
            "/begin PROJECT p \"\"",
            "ASAP2_VERSION 1 71\n/begin PROJECT p \"\" /begin MODULE m \"\" /end PROJECT",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn latin1_files_are_decoded() {
        let dir = std::env::temp_dir().join(format!("canexus-a2l-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("latin1.a2l");
        let text = MODULE.replace("Drehzahl \\\"Soll\\\" // Δ", "Drehzahl f\u{fc}r Motor");
        let bytes: Vec<u8> = text.chars().map(|c| c as u32 as u8).collect();
        std::fs::write(&path, bytes).unwrap();
        let a2l = load(&path).unwrap();
        assert_eq!(a2l.descriptions[0].1, "Drehzahl f\u{fc}r Motor");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_table_names_whole_stored_values() {
        let pairs: String = (0..300).map(|n| format!("{n} \"t{n}\" ")).collect();
        let text = format!(
            r#"ASAP2_VERSION 1 71
/begin PROJECT p ""
  /begin MODULE m ""
    /begin COMPU_METHOD state "" TAB_VERB "%2.0" "" COMPU_TAB_REF state /end COMPU_METHOD
    /begin COMPU_METHOD range "" TAB_VERB "%2.0" "" COMPU_TAB_REF range /end COMPU_METHOD
    /begin COMPU_METHOD wide "" TAB_VERB "%2.0" "" COMPU_TAB_REF wide /end COMPU_METHOD
    /begin COMPU_METHOD many "" TAB_VERB "%2.0" "" COMPU_TAB_REF many /end COMPU_METHOD
    /begin COMPU_METHOD lost "" TAB_VERB "%2.0" "" COMPU_TAB_REF lost /end COMPU_METHOD
    /begin COMPU_VTAB state "" TAB_VERB 5 3 "Limp home" 0 "Off" 1 " On " 1.5 "?" 0 "Again"
      DEFAULT_VALUE "Unknown" /end COMPU_VTAB
    /begin COMPU_VTAB_RANGE range "" 3 0 2 "Cold" 3 3 "" -1 -1 "Fault" /end COMPU_VTAB_RANGE
    /begin COMPU_VTAB_RANGE wide "" 1 0 65535 "All" /end COMPU_VTAB_RANGE
    /begin COMPU_VTAB many "" TAB_VERB 300 {pairs} /end COMPU_VTAB
    /begin MEASUREMENT state "" UBYTE state 0 0 0 3 SYMBOL_LINK "engine.state" 0 /end MEASUREMENT
    /begin MEASUREMENT bit "" UBYTE state 0 0 0 3 BIT_MASK 0x1 /end MEASUREMENT
    /begin CHARACTERISTIC range "" VALUE 0 R 0 range 0 3 /end CHARACTERISTIC
    /begin CHARACTERISTIC wide "" VALUE 0 R 0 wide 0 3 /end CHARACTERISTIC
    /begin CHARACTERISTIC many "" VALUE 0 R 0 many 0 3 /end CHARACTERISTIC
    /begin CHARACTERISTIC lost "" VALUE 0 R 0 lost 0 3 /end CHARACTERISTIC
  /end MODULE
/end PROJECT
"#
        );
        let parameters = parse(&text).unwrap().parameters;
        let find = |name: &str| parameters.iter().find(|item| item.name == name).unwrap();
        let texts = |name: &str| -> Vec<(i64, &str)> {
            let texts = find(name).texts.iter().flatten();
            texts.map(|(value, text)| (*value, &**text)).collect()
        };
        assert_eq!(texts("state"), [(0, "Off"), (1, "On"), (3, "Limp home")]);
        assert_eq!(
            texts("range"),
            [(-1, "Fault"), (0, "Cold"), (1, "Cold"), (2, "Cold")]
        );
        for none in ["bit", "wide", "many", "lost"] {
            assert_eq!(find(none).texts, None, "{none}");
        }
        assert!(find("state").measured && !find("range").measured);
        assert_eq!(find("state").symbol.as_deref(), Some("engine.state"));
        assert_eq!(find("state").limits, Err(NoLimits::Texts));
        assert_eq!(find("wide").limits, Err(NoLimits::Conversion));
        assert_eq!(one_line("a\nb"), "a b");
        assert_eq!(one_line(&"ä".repeat(100)).len(), MAX_TEXT_BYTES);
    }
}
