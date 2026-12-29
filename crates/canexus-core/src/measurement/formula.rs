//! Formulas of computed signals (REQ-SIG-013).
//!
//! A formula is one arithmetic expression over named inputs, such as
//! `torque * speed / 9550`. It has no state, loops or side effects, so its
//! cost is bounded by its length. An undefined result (`0 / 0`, the root of a
//! negative number) stays undefined through every further step, also through
//! comparisons, `min` and `if`: it never becomes a plausible value.

use std::fmt;

/// Longest formula in bytes.
pub const MAX_FORMULA_BYTES: usize = 4096;
/// Most different inputs of one formula.
pub const MAX_FORMULA_INPUTS: usize = 16;
const MAX_OPS: usize = 512;
const MAX_STACK: usize = 64;
const MAX_NESTING: usize = 48;

/// Why a text is not a formula.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FormulaError {
    /// Character position in the text, counted from 0.
    pub position: usize,
    /// Text for the user.
    pub message: String,
}

impl fmt::Display for FormulaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (character {})", self.message, self.position + 1)
    }
}

impl std::error::Error for FormulaError {}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Binary {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Power,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Equal,
    NotEqual,
    And,
    Or,
    Min,
    Max,
    Atan2,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Unary {
    Negate,
    Not,
    Abs,
    Sqrt,
    Exp,
    Ln,
    Log10,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Floor,
    Ceil,
    Round,
}

/// Functions with their number of arguments, for the parser and the help.
const UNARY: [(&str, Unary); 14] = [
    ("abs", Unary::Abs),
    ("sqrt", Unary::Sqrt),
    ("exp", Unary::Exp),
    ("ln", Unary::Ln),
    ("log10", Unary::Log10),
    ("sin", Unary::Sin),
    ("cos", Unary::Cos),
    ("tan", Unary::Tan),
    ("asin", Unary::Asin),
    ("acos", Unary::Acos),
    ("atan", Unary::Atan),
    ("floor", Unary::Floor),
    ("ceil", Unary::Ceil),
    ("round", Unary::Round),
];
const BINARY: [(&str, Binary); 4] = [
    ("min", Binary::Min),
    ("max", Binary::Max),
    ("pow", Binary::Power),
    ("atan2", Binary::Atan2),
];
/// Words that cannot name an input besides the functions.
const RESERVED: [&str; 5] = ["pi", "if", "and", "or", "not"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Number(f64),
    Input(usize),
    Unary(Unary),
    Binary(Binary),
    /// Condition, value if true, value if false.
    If,
}

/// Whether `name` can name an input in a formula.
#[must_use]
pub fn valid_input_name(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(is_name_start)
        && name.chars().all(is_name_part)
        && !RESERVED.contains(&name)
        && !UNARY.iter().any(|(known, _)| *known == name)
        && !BINARY.iter().any(|(known, _)| *known == name)
}

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_name_part(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A checked formula, ready to be computed.
#[derive(Clone, Debug, PartialEq)]
pub struct Formula {
    /// Postfix order; never needs more than [`MAX_STACK`] places.
    ops: Vec<Op>,
    inputs: Vec<String>,
}

impl Formula {
    /// Reads a formula.
    ///
    /// Numbers use a point. From weak to strong: `or`, `and`, `not`,
    /// comparisons (1 if true, else 0), `+ -`, `* / %`, the sign, `^`.
    /// Functions: `if(condition, then, else)`, `min` and `max` of two or more
    /// values, `pow`, `atan2` and those of one value. `pi` is a constant.
    pub fn parse(text: &str) -> Result<Self, FormulaError> {
        if text.len() > MAX_FORMULA_BYTES {
            return Err(FormulaError {
                position: 0,
                message: format!("The formula is longer than {MAX_FORMULA_BYTES} bytes"),
            });
        }
        let mut parser = Parser {
            chars: text.trim_end().chars().collect(),
            at: 0,
            nesting: 0,
            depth: 0,
            formula: Self {
                ops: Vec::new(),
                inputs: Vec::new(),
            },
        };
        parser.expression(0)?;
        parser.space();
        match parser.peek() {
            None => Ok(parser.formula),
            Some(c) => Err(parser.error(&format!("Expected an operator instead of '{c}'"))),
        }
    }

    /// Names of the inputs, in the order of their first use.
    #[must_use]
    pub fn inputs(&self) -> &[String] {
        &self.inputs
    }

    /// Result for one value per input. Not finite if it is undefined.
    /// Missing values count as undefined.
    #[must_use]
    pub fn compute(&self, values: &[f64]) -> f64 {
        let mut stack = [f64::NAN; MAX_STACK];
        let mut top = 0;
        for op in &self.ops {
            let value = match *op {
                Op::Number(value) => value,
                Op::Input(index) => values.get(index).copied().unwrap_or(f64::NAN),
                Op::Unary(function) => {
                    top -= 1;
                    unary(function, stack[top])
                }
                Op::Binary(function) => {
                    top -= 2;
                    binary(function, stack[top], stack[top + 1])
                }
                Op::If => {
                    top -= 3;
                    match stack[top] {
                        condition if condition.is_nan() => f64::NAN,
                        0.0 => stack[top + 2],
                        _ => stack[top + 1],
                    }
                }
            };
            stack[top] = value;
            top += 1;
        }
        stack[0]
    }

    /// Two inputs with different units that are added, compared or chosen
    /// between, by their positions. `units` has one text per input, empty if
    /// unknown. The unit of a product is not derived, so `kmh / 3.6 + ms` is
    /// not questioned.
    #[must_use]
    pub fn unit_conflict(&self, units: &[&str]) -> Option<(usize, usize)> {
        // The input whose unit a value has.
        let mut stack: Vec<Option<usize>> = Vec::with_capacity(MAX_STACK);
        let unit = |index: usize| units.get(index).copied().filter(|unit| !unit.is_empty());
        let differ = |a: Option<usize>, b: Option<usize>| {
            let (a, b) = (a?, b?);
            (unit(a)? != unit(b)?).then_some((a, b))
        };
        for op in &self.ops {
            let value = match *op {
                Op::Number(_) => None,
                Op::Input(index) => unit(index).map(|_| index),
                Op::Unary(function) => {
                    let value = stack.pop()?;
                    value.filter(|_| {
                        matches!(
                            function,
                            Unary::Negate | Unary::Abs | Unary::Floor | Unary::Ceil | Unary::Round
                        )
                    })
                }
                Op::Binary(function) => {
                    let (b, a) = (stack.pop()?, stack.pop()?);
                    match function {
                        Binary::Add | Binary::Subtract | Binary::Min | Binary::Max => {
                            if let Some(conflict) = differ(a, b) {
                                return Some(conflict);
                            }
                            a.or(b)
                        }
                        Binary::Less
                        | Binary::LessOrEqual
                        | Binary::Greater
                        | Binary::GreaterOrEqual
                        | Binary::Equal
                        | Binary::NotEqual => {
                            if let Some(conflict) = differ(a, b) {
                                return Some(conflict);
                            }
                            None
                        }
                        _ => None,
                    }
                }
                Op::If => {
                    let (b, a, _) = (stack.pop()?, stack.pop()?, stack.pop()?);
                    if let Some(conflict) = differ(a, b) {
                        return Some(conflict);
                    }
                    a.or(b)
                }
            };
            stack.push(value);
        }
        None
    }
}

fn unary(function: Unary, a: f64) -> f64 {
    match function {
        Unary::Negate => -a,
        Unary::Not if a.is_nan() => a,
        Unary::Not => truth(a == 0.0),
        Unary::Abs => a.abs(),
        Unary::Sqrt => a.sqrt(),
        Unary::Exp => a.exp(),
        Unary::Ln => a.ln(),
        Unary::Log10 => a.log10(),
        Unary::Sin => a.sin(),
        Unary::Cos => a.cos(),
        Unary::Tan => a.tan(),
        Unary::Asin => a.asin(),
        Unary::Acos => a.acos(),
        Unary::Atan => a.atan(),
        Unary::Floor => a.floor(),
        Unary::Ceil => a.ceil(),
        Unary::Round => a.round(),
    }
}

fn truth(value: bool) -> f64 {
    f64::from(u8::from(value))
}

fn binary(function: Binary, a: f64, b: f64) -> f64 {
    // `min`, `max`, `pow(1, x)` and comparisons would hide it.
    if a.is_nan() || b.is_nan() {
        return f64::NAN;
    }
    match function {
        Binary::Add => a + b,
        Binary::Subtract => a - b,
        Binary::Multiply => a * b,
        // Not infinite, which a comparison would accept.
        Binary::Divide | Binary::Remainder if b == 0.0 => f64::NAN,
        Binary::Divide => a / b,
        Binary::Remainder => a % b,
        Binary::Power => a.powf(b),
        Binary::Less => truth(a < b),
        Binary::LessOrEqual => truth(a <= b),
        Binary::Greater => truth(a > b),
        Binary::GreaterOrEqual => truth(a >= b),
        Binary::Equal => truth(a == b),
        Binary::NotEqual => truth(a != b),
        Binary::And => truth(a != 0.0 && b != 0.0),
        Binary::Or => truth(a != 0.0 || b != 0.0),
        Binary::Min => a.min(b),
        Binary::Max => a.max(b),
        Binary::Atan2 => a.atan2(b),
    }
}

/// Binding strength of the comparison operators, which do not chain.
const COMPARISON: u8 = 3;
const SIGN: u8 = 6;

struct Parser {
    chars: Vec<char>,
    at: usize,
    nesting: usize,
    /// Places in use after the operations so far.
    depth: usize,
    formula: Formula,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn space(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
    }

    fn error(&self, message: &str) -> FormulaError {
        FormulaError {
            position: self.at,
            message: message.to_owned(),
        }
    }

    fn push(&mut self, op: Op) -> Result<(), FormulaError> {
        self.depth = match op {
            Op::Number(_) | Op::Input(_) => self.depth + 1,
            Op::Unary(_) => self.depth,
            Op::Binary(_) => self.depth - 1,
            Op::If => self.depth - 2,
        };
        if self.depth > MAX_STACK || self.formula.ops.len() >= MAX_OPS {
            return Err(self.error("The formula is too long"));
        }
        self.formula.ops.push(op);
        Ok(())
    }

    /// The word at the current position, without consuming it.
    fn word(&self) -> String {
        let rest = self.chars.get(self.at..).unwrap_or_default();
        if !rest.first().copied().is_some_and(is_name_start) {
            return String::new();
        }
        rest.iter()
            .copied()
            .take_while(|c| is_name_part(*c))
            .collect()
    }

    /// The operator at the current position with its strength and length.
    fn operator(&mut self) -> Option<(Binary, u8, usize)> {
        self.space();
        match self.word().as_str() {
            "or" => return Some((Binary::Or, 0, 2)),
            "and" => return Some((Binary::And, 1, 3)),
            _ => {}
        }
        let next = self.chars.get(self.at + 1).copied();
        Some(match (self.peek()?, next) {
            ('<', Some('=')) => (Binary::LessOrEqual, COMPARISON, 2),
            ('>', Some('=')) => (Binary::GreaterOrEqual, COMPARISON, 2),
            ('=', Some('=')) => (Binary::Equal, COMPARISON, 2),
            ('!', Some('=')) => (Binary::NotEqual, COMPARISON, 2),
            ('<', _) => (Binary::Less, COMPARISON, 1),
            ('>', _) => (Binary::Greater, COMPARISON, 1),
            ('+', _) => (Binary::Add, 4, 1),
            ('-', _) => (Binary::Subtract, 4, 1),
            ('*', _) => (Binary::Multiply, 5, 1),
            ('/', _) => (Binary::Divide, 5, 1),
            ('%', _) => (Binary::Remainder, 5, 1),
            ('^', _) => (Binary::Power, 7, 1),
            _ => return None,
        })
    }

    /// Reads operators at least as strong as `least`.
    fn expression(&mut self, least: u8) -> Result<(), FormulaError> {
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            return Err(self.error("The formula is nested too deeply"));
        }
        self.operand()?;
        let mut compared = false;
        while let Some((operator, strength, length)) = self.operator() {
            if strength < least {
                break;
            }
            if strength == COMPARISON && std::mem::replace(&mut compared, true) {
                return Err(self.error("Join two comparisons with 'and'"));
            }
            self.at += length;
            // `^` groups from the right, all others from the left.
            self.expression(if operator == Binary::Power {
                SIGN
            } else {
                strength + 1
            })?;
            self.push(Op::Binary(operator))?;
        }
        self.nesting -= 1;
        Ok(())
    }

    fn operand(&mut self) -> Result<(), FormulaError> {
        self.space();
        match self.peek() {
            None => Err(self.error("The formula ends where a value is expected")),
            Some('-') => {
                self.at += 1;
                self.expression(SIGN)?;
                self.push(Op::Unary(Unary::Negate))
            }
            Some('+') => {
                self.at += 1;
                self.expression(SIGN)
            }
            Some('(') => {
                self.at += 1;
                self.expression(0)?;
                self.expect(')')
            }
            Some(c) if c.is_ascii_digit() || c == '.' => self.number(),
            Some(c) if is_name_start(c) => self.name(),
            Some(c) => Err(self.error(&format!("Unexpected character '{c}'"))),
        }
    }

    fn expect(&mut self, wanted: char) -> Result<(), FormulaError> {
        self.space();
        if self.peek() == Some(wanted) {
            self.at += 1;
            return Ok(());
        }
        Err(self.error(&format!("Expected '{wanted}'")))
    }

    fn number(&mut self) -> Result<(), FormulaError> {
        let start = self.at;
        let mut text = String::new();
        while let Some(c) = self.peek() {
            let sign = matches!(c, '+' | '-') && text.ends_with(['e', 'E']);
            if !(c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E') || sign) {
                break;
            }
            text.push(c);
            self.at += 1;
        }
        let value = text.parse().ok().filter(|value: &f64| value.is_finite());
        let joined = self.peek().is_some_and(is_name_start);
        let Some(value) = value.filter(|_| !joined) else {
            self.at = start;
            return Err(self.error("Not a number"));
        };
        if self.peek() == Some(',') && self.nesting == 1 {
            return Err(self.error("Write numbers with a point instead of a comma"));
        }
        self.push(Op::Number(value))
    }

    fn name(&mut self) -> Result<(), FormulaError> {
        let start = self.at;
        let name = self.word();
        self.at += name.chars().count();
        if name == "not" {
            self.expression(2)?;
            return self.push(Op::Unary(Unary::Not));
        }
        if name == "pi" {
            return self.push(Op::Number(std::f64::consts::PI));
        }
        self.space();
        let call = self.peek() == Some('(');
        let single = UNARY.iter().find(|(known, _)| *known == name);
        let double = BINARY.iter().find(|(known, _)| *known == name);
        if name == "if" || single.is_some() || double.is_some() {
            if !call {
                return Err(self.error(&format!("Expected '(' after {name}")));
            }
            self.at += 1;
            let wanted = if name == "if" {
                3
            } else {
                1 + usize::from(double.is_some())
            };
            self.expression(0)?;
            for _ in 1..wanted {
                self.expect(',')?;
                self.expression(0)?;
            }
            if let Some((_, function)) = single {
                self.push(Op::Unary(*function))?;
            } else if let Some((_, function)) = double {
                self.push(Op::Binary(*function))?;
                let many = matches!(function, Binary::Min | Binary::Max);
                loop {
                    self.space();
                    if !many || self.peek() != Some(',') {
                        break;
                    }
                    self.at += 1;
                    self.expression(0)?;
                    self.push(Op::Binary(*function))?;
                }
            } else {
                self.push(Op::If)?;
            }
            return self.expect(')');
        }
        if call || !valid_input_name(&name) {
            self.at = start;
            return Err(self.error(&if call {
                format!("There is no function {name}")
            } else {
                format!("{name} is not a value")
            }));
        }
        let known = self.formula.inputs.iter().position(|input| *input == name);
        let index = match known {
            Some(index) => index,
            None if self.formula.inputs.len() >= MAX_FORMULA_INPUTS => {
                self.at = start;
                return Err(self.error(&format!("At most {MAX_FORMULA_INPUTS} inputs")));
            }
            None => {
                self.formula.inputs.push(name);
                self.formula.inputs.len() - 1
            }
        };
        self.push(Op::Input(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compute(text: &str, values: &[f64]) -> f64 {
        let formula = Formula::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"));
        assert_eq!(formula.inputs().len(), values.len(), "{text}");
        formula.compute(values)
    }

    #[test]
    fn operators_bind_as_in_common_notation() {
        for (text, wanted) in [
            ("1 + 2 * 3", 7.0),
            ("(1 + 2) * 3", 9.0),
            ("10 - 4 - 3", 3.0),
            ("100 / 10 / 2", 5.0),
            ("7 % 4", 3.0),
            ("2 ^ 3 ^ 2", 512.0),
            ("-2 ^ 2", -4.0),
            ("2 ^ -1", 0.5),
            ("2 * -3", -6.0),
            ("--3", 3.0),
            ("1.5e3 + .5", 1500.5),
            ("1e-3", 0.001),
            ("1 + 1 == 2", 1.0),
            ("1 < 2 and 3 <= 3", 1.0),
            ("1 > 2 or not 0", 1.0),
            ("not 1 == 2", 1.0),
            ("0 and 0 or 1", 1.0),
            ("1 != 1", 0.0),
            ("if(2 > 1, 10, 20)", 10.0),
            ("if(0, 10, 20)", 20.0),
            ("min(3, 1, 2) + max(3, 1)", 4.0),
            ("pow(2, 10)", 1024.0),
            ("abs(-3) + sqrt(16) + round(2.5)", 10.0),
            ("floor(-1.5) + ceil(1.2)", 0.0),
            ("log10(1000) + ln(exp(2))", 5.0),
            ("cos(pi)", -1.0),
        ] {
            assert!((compute(text, &[]) - wanted).abs() < 1e-12, "{text}");
        }
    }

    #[test]
    fn inputs_are_listed_once_in_the_order_of_use() {
        let formula = Formula::parse("drehmoment_1 * Überdrehzahl / 9550 + drehmoment_1").unwrap();
        assert_eq!(formula.inputs(), ["drehmoment_1", "Überdrehzahl"]);
        assert_eq!(formula.compute(&[9550.0, 2.0]), 9552.0);
        assert!(formula.compute(&[1.0]).is_nan());
    }

    #[test]
    fn an_undefined_result_is_never_hidden() {
        for text in [
            "a / 0",
            "a % 0",
            "a / 0 > 1",
            "min(a / 0, 1)",
            "max(1, a / 0)",
            "if(a / 0, 1, 2)",
            "not (a / 0)",
            "a / 0 or 1",
            "(a / 0) ^ 0",
            "sqrt(-a) < 1",
            "ln(-a)",
        ] {
            assert!(!compute(text, &[1.0]).is_finite(), "{text}");
        }
        // The unused side does not count.
        assert_eq!(compute("if(a == 0, 0, 1 / a)", &[0.0]), 0.0);
    }

    #[test]
    fn errors_name_the_place() {
        for (text, position, part) in [
            ("", 0, "ends"),
            ("a +", 3, "ends"),
            ("a b", 2, "operator"),
            ("(a", 2, "')'"),
            ("a)", 1, "operator"),
            ("a = b", 2, "operator"),
            ("1 < 2 < 3", 6, "and"),
            ("sinus(a)", 0, "sinus"),
            ("sin a", 4, "'('"),
            ("pow(1)", 5, "','"),
            ("if(1, 2)", 7, "','"),
            ("1,5 * a", 1, "point"),
            ("1.2.3", 0, "number"),
            ("3x", 0, "number"),
            ("a # b", 2, "operator"),
            ("$a", 0, "'$'"),
            ("a + and", 4, "and"),
        ] {
            let error = Formula::parse(text).unwrap_err();
            assert_eq!(error.position, position, "{text}: {error}");
            assert!(error.message.contains(part), "{text}: {error}");
        }
    }

    #[test]
    fn size_and_nesting_are_bounded() {
        let nested = |count: usize| format!("{}a{}", "(".repeat(count), ")".repeat(count));
        assert!(Formula::parse(&nested(40)).is_ok());
        assert!(Formula::parse(&nested(4000 / 2)).is_err());
        assert!(Formula::parse(&"-".repeat(4000)).is_err());
        assert!(Formula::parse(&format!("a{}", "+a".repeat(200))).is_ok());
        assert!(Formula::parse(&format!("a{}", "+a".repeat(400))).is_err());
        assert!(Formula::parse(&" ".repeat(MAX_FORMULA_BYTES + 1)).is_err());
        let sum = |count: usize| {
            let names: Vec<_> = (0..count).map(|index| format!("s{index}")).collect();
            Formula::parse(&names.join("+"))
        };
        assert!(sum(MAX_FORMULA_INPUTS).is_ok());
        assert!(sum(MAX_FORMULA_INPUTS + 1).is_err());
    }

    #[test]
    fn different_units_are_noticed_where_they_must_agree() {
        let conflict = |text: &str| {
            let formula = Formula::parse(text).unwrap();
            let units: Vec<_> = formula
                .inputs()
                .iter()
                .map(|name| match name.as_str() {
                    "speed" => "km/h",
                    "wheel" => "m/s",
                    "other" => "km/h",
                    _ => "",
                })
                .collect();
            let found = formula.unit_conflict(&units);
            found.map(|(a, b)| (units[a].to_owned(), units[b].to_owned()))
        };
        for text in [
            "speed + wheel",
            "speed - 1 - wheel",
            "max(abs(speed), wheel)",
            "-speed > wheel",
            "if(raw, speed, wheel)",
        ] {
            assert_eq!(
                conflict(text),
                Some(("km/h".into(), "m/s".into())),
                "{text}"
            );
        }
        for text in [
            "speed + other",
            "speed / 3.6 + wheel",
            "speed * wheel",
            "speed + raw",
            "speed + 1",
        ] {
            assert_eq!(conflict(text), None, "{text}");
        }
    }

    #[test]
    fn functions_and_words_cannot_name_an_input() {
        for name in ["speed", "_1", "Öltemperatur", "e"] {
            assert!(valid_input_name(name), "{name}");
        }
        for name in ["", "1a", "a b", "a.b", "min", "sin", "pi", "if", "and"] {
            assert!(!valid_input_name(name), "{name}");
        }
    }
}
