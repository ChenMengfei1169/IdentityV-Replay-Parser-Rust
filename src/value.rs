//! Dynamic value model shared by the pickle reader and the replay logic.
//!
//! The Python original works on arbitrary pickle trees, so the port needs a
//! tagged value type. Containers are reference counted to keep cloning cheap;
//! the data is never mutated through a shared handle.

use std::rc::Rc;

use smol_str::SmolStr;

/// A pickle value: the Rust counterpart of Python's object model as far as the
/// replay files reach it.
#[derive(Clone)]
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(SmolStr),
    Bytes(Rc<[u8]>),
    List(Rc<Vec<Value>>),
    Tuple(Rc<Vec<Value>>),
    Set(Rc<Vec<Value>>),
    Dict(Rc<Dict>),
    ObjectId([u8; 12]),
    Instance(Rc<Instance>),
}

/// An object pickled by reference: GLOBAL + REDUCE + BUILD.
#[derive(Clone)]
pub struct Instance {
    pub module: SmolStr,
    pub name: SmolStr,
    pub state: Option<Value>,
}

impl Instance {
    pub fn is_object_id(&self) -> bool {
        self.module == "bson.objectid" && self.name == "ObjectId"
    }
}

/// An insertion ordered mapping. Python dicts preserve insertion order and the
/// replay files depend on it for the genius page ordering.
#[derive(Clone, Default)]
pub struct Dict {
    pub items: Vec<(Value, Value)>,
}

impl Dict {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            items: Vec::with_capacity(capacity),
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Look a string key up; only string keys match.
    pub fn find(&self, key: &str) -> Option<&Value> {
        self.items
            .iter()
            .find(|(k, _)| k.as_str() == Some(key))
            .map(|(_, v)| v)
    }

    pub fn find_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.items
            .iter_mut()
            .find(|(k, _)| k.as_str() == Some(key))
            .map(|(_, v)| v)
    }

    /// Python's dict[key] = value: replace an equal key, otherwise append.
    pub fn set(&mut self, key: Value, value: Value) {
        for slot in self.items.iter_mut() {
            if slot.0.key_eq(&key) {
                slot.1 = value;
                return;
            }
        }
        self.items.push((key, value));
    }

    pub fn set_str(&mut self, key: &str, value: Value) {
        self.set(Value::from_str(key), value);
    }
}

impl Value {
    // The name mirrors the other constructors (from_string / from_bytes / ...);
    // it is deliberately not the FromStr trait.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(text: &str) -> Value {
        Value::Str(SmolStr::new(text))
    }

    pub fn from_string(text: String) -> Value {
        Value::Str(SmolStr::from(text))
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Value {
        Value::Bytes(Rc::from(bytes))
    }

    pub fn from_list(items: Vec<Value>) -> Value {
        Value::List(Rc::new(items))
    }

    pub fn from_tuple(items: Vec<Value>) -> Value {
        Value::Tuple(Rc::new(items))
    }

    pub fn from_set(items: Vec<Value>) -> Value {
        Value::Set(Rc::new(items))
    }

    pub fn from_dict(dict: Dict) -> Value {
        Value::Dict(Rc::new(dict))
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Value::None)
    }

    pub fn is_int(&self) -> bool {
        matches!(self, Value::Int(_))
    }

    /// int or bool: the two types Python's isinstance(x, int) accepts.
    pub fn is_number_like(&self) -> bool {
        matches!(self, Value::Int(_) | Value::Bool(_))
    }

    pub fn is_string(&self) -> bool {
        matches!(self, Value::Str(_))
    }

    pub fn is_dict(&self) -> bool {
        matches!(self, Value::Dict(_))
    }

    pub fn is_list(&self) -> bool {
        matches!(self, Value::List(_))
    }

    pub fn is_instance(&self) -> bool {
        matches!(self, Value::Instance(_))
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_int_or(&self, fallback: i64) -> i64 {
        match self {
            Value::Int(value) => *value,
            Value::Bool(value) => i64::from(*value),
            Value::Float(value) => *value as i64,
            _ => fallback,
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            Value::Float(value) => Some(*value),
            Value::Int(value) => Some(*value as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(text) => Some(text.as_str()),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_tuple(&self) -> Option<&[Value]> {
        match self {
            Value::Tuple(items) => Some(items),
            _ => None,
        }
    }

    /// Lists, tuples and sets together; pickle uses them interchangeably where
    /// an argument sequence is expected.
    pub fn as_sequence(&self) -> Option<&[Value]> {
        match self {
            Value::List(items) | Value::Tuple(items) | Value::Set(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&Dict> {
        match self {
            Value::Dict(dict) => Some(dict),
            _ => None,
        }
    }

    pub fn as_instance(&self) -> Option<&Instance> {
        match self {
            Value::Instance(instance) => Some(instance),
            _ => None,
        }
    }

    /// Python truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Value::None => false,
            Value::Bool(value) => *value,
            Value::Int(value) => *value != 0,
            Value::Float(value) => *value != 0.0,
            Value::Str(text) => !text.is_empty(),
            Value::Bytes(bytes) => !bytes.is_empty(),
            Value::List(items) | Value::Tuple(items) | Value::Set(items) => !items.is_empty(),
            Value::Dict(dict) => !dict.is_empty(),
            _ => true,
        }
    }

    /// Key equality for dict assignment: strings compare as strings and integers
    /// as integers, everything else only ever appends.
    fn key_eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Int(a), Value::Bool(b)) => *a == i64::from(*b),
            (Value::Bool(a), Value::Int(b)) => i64::from(*a) == *b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            _ => false,
        }
    }
}

/// Python's str(value).
pub fn py_str(value: &Value) -> String {
    match value {
        Value::None => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Int(number) => number.to_string(),
        Value::Float(number) => format_float(*number),
        Value::Str(text) => text.to_string(),
        Value::Bytes(bytes) => format_bytes(bytes),
        Value::ObjectId(id) => hex_id(id),
        other => py_repr(other),
    }
}

/// Python's repr(value) for the values that can reach it here.
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::Str(text) => {
            let quote = if text.contains('\'') && !text.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::with_capacity(text.len() + 2);
            out.push(quote);
            for ch in text.chars() {
                if ch == quote {
                    out.push('\\');
                    out.push(ch);
                    continue;
                }
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    _ => out.push(ch),
                }
            }
            out.push(quote);
            out
        }
        Value::List(items) => {
            let inner: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Tuple(items) => {
            let inner: Vec<String> = items.iter().map(py_repr).collect();
            if inner.len() == 1 {
                format!("({},)", inner[0])
            } else {
                format!("({})", inner.join(", "))
            }
        }
        Value::Set(items) => {
            if items.is_empty() {
                "set()".to_string()
            } else {
                let inner: Vec<String> = items.iter().map(py_repr).collect();
                format!("{{{}}}", inner.join(", "))
            }
        }
        Value::Dict(dict) => {
            let inner: Vec<String> = dict
                .items
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr(k), py_repr(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
        Value::Instance(instance) => format!("<{}>", instance.name),
        Value::ObjectId(id) => format!("ObjectId('{}')", hex_id(id)),
        other => py_str(other),
    }
}

/// Python's repr() of a bytes object.
fn format_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 3);
    out.push('b');
    out.push('\'');
    for byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\'' => out.push_str("\\'"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(*byte as char),
            _ => {
                out.push_str("\\x");
                out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
                out.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
            }
        }
    }
    out.push('\'');
    out
}

/// Lower case hex of a 12 byte ObjectId.
pub fn hex_id(id: &[u8; 12]) -> String {
    let mut out = String::with_capacity(24);
    for byte in id {
        out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        out.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    out
}

/// Python's repr(float): shortest round-trip digits, then Python's choice
/// between fixed and scientific notation.
pub fn format_float(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "inf".to_string()
        } else {
            "-inf".to_string()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".to_string()
        } else {
            "0.0".to_string()
        };
    }

    // LowerExp yields the shortest mantissa that round-trips, e.g. -1.2345e-7.
    let scientific = format!("{:e}", value);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("LowerExp always has an exponent");
    let exponent: i32 = exponent
        .parse()
        .expect("LowerExp writes a decimal exponent");
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.trim_start_matches('-');
    let digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();

    let mut out = String::with_capacity(digits.len() + 8);
    if negative {
        out.push('-');
    }
    if !(-4..16).contains(&exponent) {
        out.push(digits.as_bytes()[0] as char);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        let magnitude = exponent.unsigned_abs();
        if magnitude < 10 {
            out.push('0');
        }
        out.push_str(&magnitude.to_string());
    } else if exponent >= 0 {
        let integer_digits = exponent as usize + 1;
        if digits.len() <= integer_digits {
            out.push_str(&digits);
            for _ in digits.len()..integer_digits {
                out.push('0');
            }
            out.push_str(".0");
        } else {
            out.push_str(&digits[..integer_digits]);
            out.push('.');
            out.push_str(&digits[integer_digits..]);
        }
    } else {
        out.push_str("0.");
        for _ in 0..(-exponent - 1) {
            out.push('0');
        }
        out.push_str(&digits);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_repr_matches_python() {
        assert_eq!(format_float(1.0), "1.0");
        assert_eq!(format_float(-1.0), "-1.0");
        assert_eq!(format_float(0.1), "0.1");
        assert_eq!(format_float(1e16), "1e+16");
        assert_eq!(format_float(1e15), "1000000000000000.0");
        assert_eq!(format_float(0.0001), "0.0001");
        assert_eq!(format_float(0.00001), "1e-05");
        assert_eq!(format_float(1.5e-7), "1.5e-07");
        assert_eq!(format_float(1795000000.0), "1795000000.0");
    }
}
