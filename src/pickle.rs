//! A from-scratch implementation of Python's pickle protocol (0-5) covering the
//! opcode subset CPython emits for Identity V replay files.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::rc::Rc;

use smol_str::SmolStr;

use crate::value::{Dict, Instance, Value};

/// Malformed or unsupported pickle stream (mirrors pickle.UnpicklingError).
#[derive(Debug, Clone)]
pub struct PickleError {
    pub message: String,
}

impl PickleError {
    pub fn new(message: impl Into<String>) -> PickleError {
        PickleError {
            message: message.into(),
        }
    }
}

impl fmt::Display for PickleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PickleError {}

fn err<T>(message: impl Into<String>) -> Result<T, PickleError> {
    Err(PickleError::new(message))
}

// Opcodes live in `pickle_ops` so the arena-backed reader shares the same table.
use crate::pickle_ops::*;

/// A cursor over the pickle byte stream.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Reader<'a> {
        Reader { data, pos: 0 }
    }

    fn eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn u8(&mut self) -> Result<u8, PickleError> {
        if self.pos >= self.data.len() {
            return err("unexpected end of pickle data");
        }
        let byte = self.data[self.pos];
        self.pos += 1;
        Ok(byte)
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], PickleError> {
        if count > self.data.len() - self.pos {
            return err("truncated pickle data");
        }
        let slice = &self.data[self.pos..self.pos + count];
        self.pos += count;
        Ok(slice)
    }

    /// Reads up to and excluding a newline; the newline itself is consumed.
    fn line(&mut self) -> Result<Cow<'a, str>, PickleError> {
        let start = self.pos;
        while self.pos < self.data.len() && self.data[self.pos] != b'\n' {
            self.pos += 1;
        }
        if self.pos >= self.data.len() {
            return err("unexpected end of pickle data (line)");
        }
        let bytes = &self.data[start..self.pos];
        let text = match std::str::from_utf8(bytes) {
            Ok(text) => Cow::Borrowed(text),
            Err(_) => Cow::Owned(String::from_utf8_lossy(bytes).into_owned()),
        };
        self.pos += 1;
        Ok(text)
    }

    fn u16le(&mut self) -> Result<u16, PickleError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32le(&mut self) -> Result<u32, PickleError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64le(&mut self) -> Result<u64, PickleError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }
}

/// Protocol 0 encodes booleans as INT 00/01 instead of a dedicated opcode.
fn parse_text_int(text: &str) -> Result<Value, PickleError> {
    if text == "00" {
        return Ok(Value::Bool(false));
    }
    if text == "01" {
        return Ok(Value::Bool(true));
    }
    match text.trim().parse::<i64>() {
        Ok(value) if value.to_string() == text.trim() || text.trim().starts_with('+') => {
            Ok(Value::Int(value))
        }
        _ => err(format!("invalid INT payload: {}", text)),
    }
}

/// Protocol 0 LONG carries an optional trailing L and may be hexadecimal.
fn parse_text_long(raw: &str) -> Result<Value, PickleError> {
    let mut text = raw.to_string();
    if text.ends_with('L') || text.ends_with('l') {
        text.pop();
    }
    let negative = text.starts_with('-');
    let digits = if negative { &text[1..] } else { &text[..] };
    let (base, body) = if digits.len() > 1 && (digits.starts_with("0x") || digits.starts_with("0X"))
    {
        (16, &digits[2..])
    } else {
        (10, digits)
    };
    match i64::from_str_radix(body, base) {
        Ok(magnitude) => Ok(Value::Int(if negative { -magnitude } else { magnitude })),
        Err(_) => err(format!("invalid LONG payload: {}", raw)),
    }
}

fn hex_value(ch: u8) -> Result<u32, PickleError> {
    hex_nibble(ch)
        .map(u32::from)
        .ok_or_else(|| PickleError::new("invalid hex digit"))
}

fn push_code_point(out: &mut String, code: u32) {
    if let Some(ch) = char::from_u32(code) {
        out.push(ch);
    }
}

/// Escape expansion for the Python 2 era UNICODE opcode.
fn decode_unicode_escape(text: &str) -> Result<String, PickleError> {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte != b'\\' || index + 1 >= bytes.len() {
            // Copy one full UTF-8 scalar at a time so existing multibyte text
            // survives untouched.
            let rest = &text[index..];
            let ch = rest.chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        index += 1;
        let marker = bytes[index];
        index += 1;
        match marker {
            b'u' => {
                if index + 4 > bytes.len() {
                    return err("truncated backslash-u escape in UNICODE opcode");
                }
                let mut code = 0u32;
                for _ in 0..4 {
                    code = (code << 4) | hex_value(bytes[index])?;
                    index += 1;
                }
                push_code_point(&mut out, code);
            }
            b'U' => {
                if index + 8 > bytes.len() {
                    return err("truncated backslash-U escape in UNICODE opcode");
                }
                let mut code = 0u32;
                for _ in 0..8 {
                    code = (code << 4) | hex_value(bytes[index])?;
                    index += 1;
                }
                push_code_point(&mut out, code);
            }
            b'x' => {
                if index + 2 > bytes.len() {
                    return err("truncated backslash-x escape in UNICODE opcode");
                }
                let value = (hex_value(bytes[index])? << 4) | hex_value(bytes[index + 1])?;
                index += 2;
                push_code_point(&mut out, value);
            }
            b'\\' => out.push('\\'),
            b'n' => out.push('\n'),
            b't' => out.push('\t'),
            b'r' => out.push('\r'),
            b'\n' => {}
            other => out.push(other as char),
        }
    }
    Ok(out)
}

/// The Python 2 STRING opcode holds a repr()'d byte string.
fn decode_repr_string(text: &str) -> Result<Vec<u8>, PickleError> {
    let bytes = text.as_bytes();
    if bytes.len() < 2 {
        return err("invalid STRING payload");
    }
    let quote = bytes[0];
    if (quote != b'\'' && quote != b'"') || bytes[bytes.len() - 1] != quote {
        return err("invalid STRING quoting");
    }
    let body = &bytes[1..bytes.len() - 1];
    let mut out = Vec::with_capacity(body.len());
    let mut index = 0;
    while index < body.len() {
        let byte = body[index];
        if byte != b'\\' || index + 1 >= body.len() {
            out.push(byte);
            index += 1;
            continue;
        }
        index += 1;
        let marker = body[index];
        index += 1;
        match marker {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'\n' => {}
            b'x' => {
                if index + 2 > body.len() {
                    return err("truncated backslash-x escape in STRING opcode");
                }
                out.push(((hex_value(body[index])? << 4) | hex_value(body[index + 1])?) as u8);
                index += 2;
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

fn make_instance(module: &str, name: &str) -> Value {
    Value::Instance(Rc::new(Instance {
        module: SmolStr::new(module),
        name: SmolStr::new(name),
        state: None,
    }))
}

fn decode_object_id(hex: &str) -> Result<[u8; 12], PickleError> {
    decode_object_id_hex(hex).ok_or_else(|| PickleError::new("invalid ObjectId hex payload"))
}

fn make_set_from(args: &Value) -> Result<Value, PickleError> {
    let items = match args {
        Value::Tuple(items) | Value::List(items) => items,
        _ => return err("expected a tuple of arguments"),
    };
    if items.len() != 1 {
        return err("set() expects exactly one argument");
    }
    let collected = match &items[0] {
        Value::List(inner) => inner.as_ref().clone(),
        Value::Tuple(inner) => inner.as_ref().clone(),
        Value::Set(inner) => inner.as_ref().clone(),
        Value::Dict(_) => Vec::new(),
        _ => return err("set() argument is not iterable"),
    };
    Ok(Value::from_set(collected))
}

fn apply_reduce(func: &Value, args: &Value) -> Result<Value, PickleError> {
    let instance = match func {
        Value::Instance(instance) => instance,
        _ => return err("REDUCE on a non-callable value"),
    };
    let module = instance.module.as_str();
    let name = instance.name.as_str();

    if (module == "__builtin__" || module == "builtins") && (name == "set" || name == "frozenset") {
        return make_set_from(args);
    }
    if module == "_codecs" && (name == "encode" || name == "decode") {
        let items = match args {
            Value::Tuple(items) | Value::List(items) => items,
            _ => return err("expected a tuple of arguments"),
        };
        let text = match items.first() {
            Some(Value::Str(text)) => text,
            Some(_) => return err("_codecs.encode expects a string"),
            None => return err("_codecs.encode without arguments"),
        };
        let encoding = match items.get(1) {
            Some(Value::Str(encoding)) => encoding.as_ref(),
            _ => "utf-8",
        };
        if matches!(encoding, "latin-1" | "latin_1" | "latin1" | "iso-8859-1") {
            return Ok(Value::from_bytes(utf8_to_latin1(text)));
        }
        return Ok(Value::from_bytes(text.as_bytes().to_vec()));
    }
    if module == "bson.objectid" && name == "ObjectId" {
        let items = match args {
            Value::Tuple(items) | Value::List(items) => items,
            _ => return err("expected a tuple of arguments"),
        };
        let first = match items.first() {
            Some(value) => value,
            None => return err("ObjectId without arguments"),
        };
        let mut id = [0u8; 12];
        match first {
            Value::Bytes(raw) => {
                if raw.len() != 12 {
                    return err("ObjectId payload is not 12 bytes");
                }
                id.copy_from_slice(raw);
            }
            Value::Str(hex) => {
                id = decode_object_id(hex)?;
            }
            _ => return err("ObjectId payload has an unsupported type"),
        }
        return Ok(Value::ObjectId(id));
    }
    if (module == "copyreg" || module == "copy_reg") && name == "_reconstructor" {
        let items = match args {
            Value::Tuple(items) | Value::List(items) => items,
            _ => return err("expected a tuple of arguments"),
        };
        let mut result = Instance {
            module: SmolStr::new_static(""),
            name: SmolStr::new_static(""),
            state: None,
        };
        if let Some(Value::Instance(inner)) = items.first() {
            result = inner.as_ref().clone();
        }
        if items.len() > 2 {
            result.state = Some(items[2].clone());
        }
        return Ok(Value::Instance(Rc::new(result)));
    }
    // Unknown callable: keep the instance so the caller can still inspect it.
    let mut result = instance.as_ref().clone();
    result.state = Some(args.clone());
    Ok(Value::Instance(Rc::new(result)))
}

fn apply_build(target: Value, state: Value) -> Result<Value, PickleError> {
    let instance = match target {
        Value::Instance(instance) => instance,
        _ => return err("BUILD applied to a non-instance value"),
    };
    if instance.is_object_id() {
        match &state {
            Value::Bytes(raw) => {
                if raw.len() != 12 {
                    return err("ObjectId state is not 12 bytes");
                }
                let mut id = [0u8; 12];
                id.copy_from_slice(raw);
                return Ok(Value::ObjectId(id));
            }
            Value::Str(hex) => {
                return match decode_object_id(hex) {
                    Ok(id) => Ok(Value::ObjectId(id)),
                    Err(error) => Err(error),
                };
            }
            _ => {}
        }
    }
    let mut instance = instance;
    if let Some(updated) = Rc::get_mut(&mut instance) {
        updated.state = Some(state);
    } else {
        let mut updated = instance.as_ref().clone();
        updated.state = Some(state);
        instance = Rc::new(updated);
    }
    Ok(Value::Instance(instance))
}

/// A string opcode payload: short strings stay inline, longer ones share an Arc.
fn value_from_utf8(raw: &[u8]) -> Value {
    match std::str::from_utf8(raw) {
        Ok(text) if text.len() <= SmolStr::INLINE_CAP => Value::Str(SmolStr::new_inline(text)),
        Ok(text) => Value::Str(SmolStr::new(text)),
        Err(_) => Value::Str(SmolStr::new(String::from_utf8_lossy(raw).as_ref())),
    }
}

/// A bytes opcode payload: copy once into the Rc instead of Vec + Rc.
fn value_from_bytes(raw: &[u8]) -> Value {
    Value::Bytes(Rc::from(raw))
}

/// Deserialize a pickle stream. Supports protocols 0 through 5.
pub fn unpickle(data: &[u8]) -> Result<Value, PickleError> {
    let mut reader = Reader::new(data);
    // One shared empty list for every EMPTY_LIST opcode. A replay file opens
    // ~2 400 lists each, so cloning this handle (a refcount bump) instead of
    // allocating a fresh Rc<Vec> per opcode removes that block entirely; the
    // COW in APPENDS/APPEND still gives each populated list its own buffer.
    let empty_list = Value::from_list(Vec::new());
    // A replay game_info.txt memoizes nearly every container it builds and the
    // indices are dense (0..n), so a flat vector beats hashing by a wide margin.
    // Pathological streams with sparse or huge indices spill into a map instead
    // of forcing a huge allocation. Replay files are a few thousand opcodes at
    // most, so sizing the memo and stack once avoids the first growth reallocations.
    let mut memo: Vec<Option<Value>> = Vec::with_capacity((data.len() / 64).clamp(64, 4096));
    let mut sparse_memo: HashMap<u64, Value> = HashMap::new();
    let mut marks: Vec<usize> = Vec::with_capacity(32);
    let mut stack: Vec<Value> = Vec::with_capacity(256);

    #[inline]
    fn memo_put(
        memo: &mut Vec<Option<Value>>,
        sparse: &mut HashMap<u64, Value>,
        index: u64,
        value: Value,
    ) {
        // 65_536 slots is 1.5 MB even when Value is 24 bytes; anything past that
        // is not the replay format and goes to the map.
        if index < MEMO_DENSE_LIMIT {
            let slot = index as usize;
            if slot >= memo.len() {
                memo.resize(slot + 1, None);
            }
            memo[slot] = Some(value);
        } else {
            sparse.insert(index, value);
        }
    }

    #[inline]
    fn memo_get<'a>(
        memo: &'a [Option<Value>],
        sparse: &'a HashMap<u64, Value>,
        index: u64,
    ) -> Option<&'a Value> {
        if index < MEMO_DENSE_LIMIT {
            memo.get(index as usize).and_then(Option::as_ref)
        } else {
            sparse.get(&index)
        }
    }

    fn pop(stack: &mut Vec<Value>) -> Result<Value, PickleError> {
        match stack.pop() {
            Some(value) => Ok(value),
            None => err("pickle stack underflow"),
        }
    }

    fn pop_to_mark(
        stack: &mut Vec<Value>,
        marks: &mut Vec<usize>,
    ) -> Result<Vec<Value>, PickleError> {
        let mark = match marks.pop() {
            Some(mark) => mark,
            None => return err("pickle mark stack underflow"),
        };
        Ok(stack.split_off(mark))
    }

    loop {
        if reader.eof() {
            return err("pickle data ended without STOP");
        }
        let op = reader.u8()?;
        match op {
            OP_PROTO => {
                let version = reader.u8()?;
                if version > 5 {
                    return err(format!("unsupported pickle protocol: {}", version));
                }
            }
            OP_FRAME => {
                reader.take(8)?;
            }
            OP_STOP => {
                return match stack.pop() {
                    Some(value) => Ok(value),
                    None => err("pickle STOP with an empty stack"),
                };
            }
            OP_MARK => marks.push(stack.len()),
            OP_POP => {
                pop(&mut stack)?;
            }
            OP_POP_MARK => {
                pop_to_mark(&mut stack, &mut marks)?;
            }
            OP_DUP => {
                let top = match stack.last() {
                    Some(value) => value.clone(),
                    None => return err("DUP on an empty stack"),
                };
                stack.push(top);
            }
            OP_NONE => stack.push(Value::None),
            OP_NEWTRUE => stack.push(Value::Bool(true)),
            OP_NEWFALSE => stack.push(Value::Bool(false)),
            OP_INT => {
                let text = reader.line()?;
                stack.push(parse_text_int(&text)?);
            }
            OP_BININT => {
                let raw = reader.u32le()?;
                stack.push(Value::Int(i64::from(raw as i32)));
            }
            OP_BININT1 => {
                let raw = reader.u8()?;
                stack.push(Value::Int(i64::from(raw)));
            }
            OP_BININT2 => {
                let raw = reader.u16le()?;
                stack.push(Value::Int(i64::from(raw)));
            }
            OP_LONG => {
                let text = reader.line()?;
                stack.push(parse_text_long(&text)?);
            }
            OP_LONG1 | OP_LONG4 => {
                let count = if op == OP_LONG1 {
                    usize::from(reader.u8()?)
                } else {
                    reader.u32le()? as usize
                };
                let bytes = reader.take(count)?;
                // Anything past eight little endian bytes cannot fit an i64; the
                // replay files never go there.
                let take = bytes.len().min(8);
                let mut bits = [0u8; 8];
                bits[..take].copy_from_slice(&bytes[..take]);
                let mut value = i64::from_le_bytes(bits);
                if take < 8 && (bytes[take - 1] & 0x80) != 0 {
                    value -= 1i64 << (8 * take);
                }
                stack.push(Value::Int(value));
            }
            OP_FLOAT => {
                let text = reader.line()?;
                let number = match text.trim() {
                    "inf" | "1e400" => f64::INFINITY,
                    "-inf" => f64::NEG_INFINITY,
                    "nan" => f64::NAN,
                    other => other.parse::<f64>().unwrap_or(f64::NAN),
                };
                stack.push(Value::Float(number));
            }
            OP_BINFLOAT => {
                let bytes = reader.take(8)?;
                let mut bits = [0u8; 8];
                bits.copy_from_slice(bytes);
                stack.push(Value::Float(f64::from_be_bytes(bits)));
            }
            OP_STRING => {
                let text = reader.line()?;
                stack.push(Value::from_bytes(decode_repr_string(&text)?));
            }
            OP_BINSTRING => {
                let count = reader.u32le()? as usize;
                stack.push(value_from_bytes(reader.take(count)?));
            }
            OP_SHORT_BINSTRING => {
                let count = usize::from(reader.u8()?);
                stack.push(value_from_bytes(reader.take(count)?));
            }
            OP_UNICODE => {
                let text = reader.line()?;
                stack.push(Value::from_string(decode_unicode_escape(&text)?));
            }
            OP_BINUNICODE => {
                let count = reader.u32le()? as usize;
                stack.push(value_from_utf8(reader.take(count)?));
            }
            OP_SHORT_BINUNICODE => {
                let count = usize::from(reader.u8()?);
                stack.push(value_from_utf8(reader.take(count)?));
            }
            OP_BINUNICODE8 => {
                let count = reader.u64le()? as usize;
                stack.push(value_from_utf8(reader.take(count)?));
            }
            OP_BINBYTES => {
                let count = reader.u32le()? as usize;
                stack.push(value_from_bytes(reader.take(count)?));
            }
            OP_SHORT_BINBYTES => {
                let count = usize::from(reader.u8()?);
                stack.push(value_from_bytes(reader.take(count)?));
            }
            OP_BINBYTES8 | OP_BYTEARRAY8 => {
                let count = reader.u64le()? as usize;
                stack.push(value_from_bytes(reader.take(count)?));
            }
            OP_EMPTY_LIST => stack.push(empty_list.clone()),
            OP_LIST => {
                let items = pop_to_mark(&mut stack, &mut marks)?;
                stack.push(Value::from_list(items));
            }
            OP_APPEND => {
                let item = pop(&mut stack)?;
                match stack.last_mut() {
                    Some(Value::List(list)) => Rc::make_mut(list).push(item),
                    Some(_) => return err("APPEND target is not a list"),
                    None => return err("APPEND without a list"),
                }
            }
            OP_APPENDS => {
                // The list sits directly below the mark, so extend it from the
                // disjoint tail slice. Going through pop_to_mark would allocate
                // a temporary Vec, and a replay file has one APPENDS per list
                // (hundreds of thousands of them).
                let mark = match marks.pop() {
                    Some(mark) => mark,
                    None => return err("pickle mark stack underflow"),
                };
                if mark == 0 {
                    return err("APPENDS without a list");
                }
                let count = stack.len() - mark;
                let reusable = matches!(
                    &stack[mark - 1],
                    Value::List(list) if list.is_empty()
                );
                if reusable {
                    // The common shape: EMPTY_LIST directly followed by APPENDS.
                    // Build the backing buffer at its final size so the list is
                    // not grown one power of two at a time (six reallocations for
                    // a 160 element talent page). An empty list is never shared
                    // in a way that matters: replacing the handle in this stack
                    // slot leaves every other holder of the empty list empty.
                    let mut items = Vec::with_capacity(count);
                    items.extend(stack.drain(mark..));
                    if let Value::List(list) = &mut stack[mark - 1] {
                        *list = Rc::new(items);
                    }
                    continue;
                }
                let mut target = std::mem::replace(&mut stack[mark - 1], Value::None);
                match &mut target {
                    Value::List(list) => Rc::make_mut(list).extend(stack.drain(mark..)),
                    _ => return err("APPENDS target is not a list"),
                }
                stack.pop();
                stack.push(target);
            }
            OP_EMPTY_TUPLE => stack.push(Value::from_tuple(Vec::new())),
            OP_TUPLE => {
                let items = pop_to_mark(&mut stack, &mut marks)?;
                stack.push(Value::from_tuple(items));
            }
            OP_TUPLE1 | OP_TUPLE2 | OP_TUPLE3 => {
                let count = match op {
                    OP_TUPLE1 => 1,
                    OP_TUPLE2 => 2,
                    _ => 3,
                };
                if stack.len() < count {
                    return err("TUPLE opcode stack underflow");
                }
                let items = stack.split_off(stack.len() - count);
                stack.push(Value::from_tuple(items));
            }
            OP_EMPTY_DICT => stack.push(Value::from_dict(Dict::new())),
            OP_DICT => {
                let items = pop_to_mark(&mut stack, &mut marks)?;
                if items.len() % 2 != 0 {
                    return err("DICT with an odd number of items");
                }
                let mut dict = Dict::with_capacity(items.len() / 2);
                let mut iter = items.into_iter();
                while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
                    dict.set(key, value);
                }
                stack.push(Value::from_dict(dict));
            }
            OP_SETITEM => {
                let value = pop(&mut stack)?;
                let key = pop(&mut stack)?;
                match stack.last_mut() {
                    Some(Value::Dict(dict)) => Rc::make_mut(dict).set(key, value),
                    Some(_) => return err("SETITEM target is not a dict"),
                    None => return err("SETITEM without a dict"),
                }
            }
            OP_SETITEMS => {
                let mark = match marks.pop() {
                    Some(mark) => mark,
                    None => return err("pickle mark stack underflow"),
                };
                if mark == 0 {
                    return err("SETITEMS without a dict");
                }
                if !(stack.len() - mark).is_multiple_of(2) {
                    return err("SETITEMS with an odd number of items");
                }
                let reusable = matches!(
                    &stack[mark - 1],
                    Value::Dict(dict) if dict.is_empty()
                );
                if reusable {
                    // EMPTY_DICT followed directly by SETITEMS is the dominant
                    // shape in replay pickles. Build the final map in one pass
                    // instead of copying the shared empty map through COW first.
                    let pair_count = (stack.len() - mark) / 2;
                    let mut dict = Dict::with_capacity(pair_count);
                    let string_keys = stack[mark..]
                        .iter()
                        .step_by(2)
                        .all(|key| matches!(key, Value::Str(_)));
                    let distinct_keys = string_keys && {
                        let keys: HashMap<&str, ()> = stack[mark..]
                            .iter()
                            .step_by(2)
                            .filter_map(Value::as_str)
                            .map(|key| (key, ()))
                            .collect();
                        keys.len() == pair_count
                    };
                    let mut drained = stack.drain(mark..);
                    if distinct_keys {
                        while let (Some(key), Some(value)) = (drained.next(), drained.next()) {
                            dict.items.push((key, value));
                        }
                    } else if string_keys {
                        while let (Some(key), Some(value)) = (drained.next(), drained.next()) {
                            dict.set(key, value);
                        }
                    } else {
                        while let (Some(key), Some(value)) = (drained.next(), drained.next()) {
                            dict.set(key, value);
                        }
                    }
                    drop(drained);
                    if let Value::Dict(slot) = &mut stack[mark - 1] {
                        *slot = Rc::new(dict);
                    }
                    continue;
                }
                let mut target = std::mem::replace(&mut stack[mark - 1], Value::None);
                let mut drained = stack.drain(mark..);
                if let Value::Dict(dict) = &mut target {
                    let dict = Rc::make_mut(dict);
                    dict.items.reserve(drained.len() / 2);
                    while let (Some(key), Some(value)) = (drained.next(), drained.next()) {
                        dict.set(key, value);
                    }
                } else {
                    return err("SETITEMS target is not a dict");
                }
                drop(drained);
                stack.pop();
                stack.push(target);
            }
            OP_EMPTY_SET => stack.push(Value::from_set(Vec::new())),
            OP_ADDITEMS => {
                let items = pop_to_mark(&mut stack, &mut marks)?;
                match stack.last_mut() {
                    Some(Value::Set(set)) => Rc::make_mut(set).extend(items),
                    Some(_) => return err("ADDITEMS target is not a set"),
                    None => return err("ADDITEMS without a set"),
                }
            }
            OP_FROZENSET => {
                let items = pop_to_mark(&mut stack, &mut marks)?;
                stack.push(Value::from_set(items));
            }
            OP_GLOBAL => {
                let module = reader.line()?;
                let name = reader.line()?;
                stack.push(make_instance(&module, &name));
            }
            OP_STACK_GLOBAL => {
                let name = pop(&mut stack)?;
                let module = pop(&mut stack)?;
                match (module, name) {
                    (Value::Str(module), Value::Str(name)) => {
                        stack.push(make_instance(&module, &name));
                    }
                    _ => return err("STACK_GLOBAL expects two strings"),
                }
            }
            OP_REDUCE => {
                let args = pop(&mut stack)?;
                let func = pop(&mut stack)?;
                stack.push(apply_reduce(&func, &args)?);
            }
            OP_BUILD => {
                let state = pop(&mut stack)?;
                let target = pop(&mut stack)?;
                stack.push(apply_build(target, state)?);
            }
            OP_NEWOBJ | OP_NEWOBJ_EX => {
                let args = pop(&mut stack)?;
                let class = pop(&mut stack)?;
                match &class {
                    Value::Instance(instance) => {
                        if !matches!(args, Value::Tuple(ref items) if items.is_empty()) {
                            return err("NEWOBJ expects an empty argument tuple");
                        }
                        let mut fresh = instance.as_ref().clone();
                        fresh.state = None;
                        stack.push(Value::Instance(Rc::new(fresh)));
                    }
                    _ => return err("NEWOBJ on a non-class value"),
                }
            }
            OP_BINPUT | OP_LONG_BINPUT => {
                let index = if op == OP_BINPUT {
                    u64::from(reader.u8()?)
                } else {
                    u64::from(reader.u32le()?)
                };
                let top = match stack.last() {
                    Some(value) => value.clone(),
                    None => return err("BINPUT with an empty stack"),
                };
                memo_put(&mut memo, &mut sparse_memo, index, top);
            }
            OP_MEMOIZE => {
                let index = (memo.len() + sparse_memo.len()) as u64;
                let top = match stack.last() {
                    Some(value) => value.clone(),
                    None => return err("MEMOIZE with an empty stack"),
                };
                memo_put(&mut memo, &mut sparse_memo, index, top);
            }
            OP_BINGET | OP_LONG_BINGET => {
                let index = if op == OP_BINGET {
                    u64::from(reader.u8()?)
                } else {
                    u64::from(reader.u32le()?)
                };
                match memo_get(&memo, &sparse_memo, index) {
                    Some(value) => stack.push(value.clone()),
                    None => return err("BINGET refers to an unknown memo slot"),
                }
            }
            other => return err(format!("unsupported pickle opcode: 0x{:02x}", other)),
        }
    }
}

/// Read a file and deserialize it.
pub fn unpickle_file(path: &Path) -> Result<Value, PickleError> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) => return err(format!("cannot open {}: {}", path.display(), error)),
    };
    unpickle(&data)
}

// --- Serialization ----------------------------------------------------------

struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn new() -> Writer {
        Writer {
            out: Vec::with_capacity(256),
        }
    }

    fn u8(&mut self, value: u8) {
        self.out.push(value);
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    fn u32le(&mut self, value: u32) {
        self.raw(&value.to_le_bytes());
    }
}

/// Emit the opcode and length prefix for a length-prefixed byte blob. The short
/// form carries a one-byte length and is used whenever the payload fits in it,
/// which is what CPython does for both the BYTES and the legacy STRING families.
fn write_bin_prefix(writer: &mut Writer, len: usize, short_op: u8, long_op: u8) {
    if len <= 0xFF {
        writer.u8(short_op);
        writer.u8(len as u8);
    } else {
        writer.u8(long_op);
        writer.u32le(len as u32);
    }
}

fn write_int(writer: &mut Writer, value: i64) {
    if (0..=0xFF).contains(&value) {
        writer.u8(OP_BININT1);
        writer.u8(value as u8);
    } else if (0..=0xFFFF).contains(&value) {
        writer.u8(OP_BININT2);
        writer.raw(&(value as u16).to_le_bytes());
    } else if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&value) {
        writer.u8(OP_BININT);
        writer.u32le(value as i32 as u32);
    } else {
        // LONG1: little endian two's complement, minimal length.
        let bits = value.to_le_bytes();
        let mut count = 8;
        while count > 1 {
            let last = bits[count - 1];
            let previous = bits[count - 2];
            if (last == 0x00 && (previous & 0x80) == 0) || (last == 0xFF && (previous & 0x80) != 0)
            {
                count -= 1;
            } else {
                break;
            }
        }
        writer.u8(OP_LONG1);
        writer.u8(count as u8);
        writer.raw(&bits[..count]);
    }
}

fn write_value(writer: &mut Writer, value: &Value, protocol: u8) {
    match value {
        Value::None => writer.u8(OP_NONE),
        Value::Bool(true) => writer.u8(OP_NEWTRUE),
        Value::Bool(false) => writer.u8(OP_NEWFALSE),
        Value::Int(number) => write_int(writer, *number),
        Value::Float(real) => {
            writer.u8(OP_BINFLOAT);
            writer.raw(&real.to_be_bytes());
        }
        Value::Str(text) => {
            writer.u8(OP_BINUNICODE);
            writer.u32le(text.len() as u32);
            writer.raw(text.as_bytes());
        }
        Value::Bytes(bytes) => {
            // Protocol 3+ has a real BYTES opcode; older protocols fall back to
            // the legacy STRING opcodes, which share the same length prefixing.
            let (short_op, long_op) = if protocol >= 3 {
                (OP_SHORT_BINBYTES, OP_BINBYTES)
            } else {
                (OP_SHORT_BINSTRING, OP_BINSTRING)
            };
            write_bin_prefix(writer, bytes.len(), short_op, long_op);
            writer.raw(bytes);
        }
        Value::List(items) => {
            if items.is_empty() {
                writer.u8(OP_EMPTY_LIST);
                return;
            }
            writer.u8(OP_EMPTY_LIST);
            writer.u8(OP_MARK);
            for item in items.iter() {
                write_value(writer, item, protocol);
            }
            writer.u8(OP_APPENDS);
        }
        Value::Tuple(items) => {
            if items.is_empty() {
                writer.u8(OP_EMPTY_TUPLE);
                return;
            }
            writer.u8(OP_MARK);
            for item in items.iter() {
                write_value(writer, item, protocol);
            }
            writer.u8(OP_TUPLE);
        }
        Value::Dict(dict) => {
            writer.u8(OP_EMPTY_DICT);
            if dict.is_empty() {
                return;
            }
            writer.u8(OP_MARK);
            for (key, item) in dict.items.iter() {
                write_value(writer, key, protocol);
                write_value(writer, item, protocol);
            }
            writer.u8(OP_SETITEMS);
        }
        Value::Set(items) => {
            // Protocol 2 has no set opcode, so emit the shape CPython produces:
            // GLOBAL __builtin__ set + list + REDUCE.
            if protocol >= 4 {
                writer.u8(OP_EMPTY_SET);
                if items.is_empty() {
                    return;
                }
                writer.u8(OP_MARK);
                for item in items.iter() {
                    write_value(writer, item, protocol);
                }
                writer.u8(OP_ADDITEMS);
                return;
            }
            writer.u8(OP_GLOBAL);
            writer.raw(b"__builtin__\nset\n");
            writer.u8(OP_EMPTY_LIST);
            writer.u8(OP_MARK);
            for item in items.iter() {
                write_value(writer, item, protocol);
            }
            writer.u8(OP_APPENDS);
            writer.u8(OP_TUPLE1);
            writer.u8(OP_REDUCE);
        }
        Value::ObjectId(id) => {
            // Match CPython exactly: ObjectId() built from no arguments, then the
            // 12 raw bytes handed over through _codecs.encode(latin-1, 'latin1')
            // and BUILD. Python 3 cannot unpickle the payload as a byte string
            // because the legacy string opcodes are decoded as ASCII.
            writer.u8(OP_GLOBAL);
            writer.raw(b"bson.objectid\nObjectId\n");
            writer.u8(OP_EMPTY_TUPLE);
            writer.u8(OP_NEWOBJ);
            writer.u8(OP_GLOBAL);
            writer.raw(b"_codecs\nencode\n");
            let latin1: String = id.iter().map(|byte| char::from(*byte)).collect();
            writer.u8(OP_BINUNICODE);
            writer.u32le(latin1.len() as u32);
            writer.raw(latin1.as_bytes());
            writer.u8(OP_SHORT_BINUNICODE);
            writer.u8(6);
            writer.raw(b"latin1");
            writer.u8(OP_TUPLE2);
            writer.u8(OP_REDUCE);
            writer.u8(OP_BUILD);
        }
        Value::Instance(instance) => {
            writer.u8(OP_GLOBAL);
            writer.raw(instance.module.as_bytes());
            writer.u8(b'\n');
            writer.raw(instance.name.as_bytes());
            writer.u8(b'\n');
            if let Some(state) = instance.state.as_ref() {
                write_value(writer, state, protocol);
                writer.u8(OP_BUILD);
            }
        }
    }
}

/// Serialize a value. Protocol 2 is the default because every Python 3
/// interpreter (and therefore the game) can read it.
pub fn pickle(value: &Value, protocol: u8) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.u8(OP_PROTO);
    writer.u8(protocol);
    write_value(&mut writer, value, protocol);
    writer.u8(OP_STOP);
    writer.out
}

/// Serialize into a file, creating or truncating it.
pub fn pickle_to_file(path: &Path, value: &Value, protocol: u8) -> Result<(), PickleError> {
    let data = pickle(value, protocol);
    match std::fs::write(path, &data) {
        Ok(()) => Ok(()),
        Err(error) => err(format!("cannot write {}: {}", path.display(), error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_scalars() {
        let value = Value::from_dict(Dict::new());
        let data = pickle(&value, 2);
        assert_eq!(data[0], OP_PROTO);
        assert_eq!(*data.last().unwrap(), OP_STOP);
        let back = unpickle(&data).expect("round trip");
        assert!(matches!(back, Value::Dict(_)));
    }

    #[test]
    fn round_trip_nested() {
        let mut inner = Dict::new();
        inner.set_str("k", Value::Int(300));
        let mut outer = Dict::new();
        outer.set_str("dict", Value::from_dict(inner));
        outer.set_str(
            "list",
            Value::from_list(vec![Value::Bool(true), Value::None]),
        );
        outer.set_str("text", Value::from_str("中文"));
        let data = pickle(&Value::from_dict(outer), 2);
        let back = unpickle(&data).expect("round trip");
        let dict = back.as_dict().expect("dict");
        assert_eq!(dict.find("text").and_then(Value::as_str), Some("中文"));
        let inner = dict.find("dict").and_then(Value::as_dict).expect("inner");
        assert_eq!(inner.find("k").and_then(Value::as_int), Some(300));
    }

    #[test]
    fn integers_use_the_smallest_encoding() {
        assert_eq!(pickle(&Value::Int(5), 2)[2], OP_BININT1);
        assert_eq!(pickle(&Value::Int(300), 2)[2], OP_BININT2);
        assert_eq!(pickle(&Value::Int(70000), 2)[2], OP_BININT);
        assert_eq!(pickle(&Value::Int(1i64 << 40), 2)[2], OP_LONG1);
    }

    #[test]
    fn duplicate_string_keys_keep_the_first_position_and_last_value() {
        let data = [
            OP_PROTO,
            2,
            OP_EMPTY_DICT,
            OP_MARK,
            OP_BINUNICODE,
            4,
            0,
            0,
            0,
            b's',
            b'a',
            b'm',
            b'e',
            OP_BININT1,
            1,
            OP_BINUNICODE,
            5,
            0,
            0,
            0,
            b'o',
            b't',
            b'h',
            b'e',
            b'r',
            OP_BININT1,
            2,
            OP_BINUNICODE,
            4,
            0,
            0,
            0,
            b's',
            b'a',
            b'm',
            b'e',
            OP_BININT1,
            3,
            OP_SETITEMS,
            OP_STOP,
        ];
        let dict = unpickle(&data).unwrap();
        let dict = dict.as_dict().unwrap();
        assert_eq!(dict.items.len(), 2);
        assert_eq!(dict.items[0].0.as_str(), Some("same"));
        assert_eq!(dict.items[0].1.as_int(), Some(3));
        assert_eq!(dict.items[1].0.as_str(), Some("other"));
    }
}
