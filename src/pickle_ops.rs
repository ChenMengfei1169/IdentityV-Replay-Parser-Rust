//! Pickle opcodes and low-level payload helpers shared by the generic
//! `pickle` reader/writer and the arena-backed `fast_pickle` reader.
//!
//! Keep the original CPython opcode spelling so a diff against its sources
//! stays readable.

pub(crate) const OP_MARK: u8 = b'(';
pub(crate) const OP_STOP: u8 = b'.';
pub(crate) const OP_POP: u8 = b'0';
pub(crate) const OP_POP_MARK: u8 = b'1';
pub(crate) const OP_DUP: u8 = b'2';
pub(crate) const OP_FLOAT: u8 = b'F';
pub(crate) const OP_INT: u8 = b'I';
pub(crate) const OP_BININT: u8 = b'J';
pub(crate) const OP_BININT1: u8 = b'K';
pub(crate) const OP_LONG: u8 = b'L';
pub(crate) const OP_BININT2: u8 = b'M';
pub(crate) const OP_NONE: u8 = b'N';
pub(crate) const OP_REDUCE: u8 = b'R';
pub(crate) const OP_STRING: u8 = b'S';
pub(crate) const OP_BINSTRING: u8 = b'T';
pub(crate) const OP_SHORT_BINSTRING: u8 = b'U';
pub(crate) const OP_UNICODE: u8 = b'V';
pub(crate) const OP_BINUNICODE: u8 = b'X';
pub(crate) const OP_APPEND: u8 = b'a';
pub(crate) const OP_BUILD: u8 = b'b';
pub(crate) const OP_GLOBAL: u8 = b'c';
pub(crate) const OP_DICT: u8 = b'd';
pub(crate) const OP_EMPTY_DICT: u8 = b'}';
pub(crate) const OP_APPENDS: u8 = b'e';
pub(crate) const OP_BINGET: u8 = b'h';
pub(crate) const OP_LONG_BINGET: u8 = b'j';
pub(crate) const OP_LIST: u8 = b'l';
pub(crate) const OP_EMPTY_LIST: u8 = b']';
pub(crate) const OP_BINPUT: u8 = b'q';
pub(crate) const OP_LONG_BINPUT: u8 = b'r';
pub(crate) const OP_SETITEM: u8 = b's';
pub(crate) const OP_TUPLE: u8 = b't';
pub(crate) const OP_EMPTY_TUPLE: u8 = b')';
pub(crate) const OP_SETITEMS: u8 = b'u';
pub(crate) const OP_BINFLOAT: u8 = b'G';
pub(crate) const OP_BINBYTES: u8 = b'B';
pub(crate) const OP_SHORT_BINBYTES: u8 = b'C';
pub(crate) const OP_PROTO: u8 = 0x80;
pub(crate) const OP_NEWOBJ: u8 = 0x81;
pub(crate) const OP_TUPLE1: u8 = 0x85;
pub(crate) const OP_TUPLE2: u8 = 0x86;
pub(crate) const OP_TUPLE3: u8 = 0x87;
pub(crate) const OP_NEWTRUE: u8 = 0x88;
pub(crate) const OP_NEWFALSE: u8 = 0x89;
pub(crate) const OP_LONG1: u8 = 0x8a;
pub(crate) const OP_LONG4: u8 = 0x8b;
pub(crate) const OP_SHORT_BINUNICODE: u8 = 0x8c;
pub(crate) const OP_BINUNICODE8: u8 = 0x8d;
pub(crate) const OP_BINBYTES8: u8 = 0x8e;
pub(crate) const OP_EMPTY_SET: u8 = 0x8f;
pub(crate) const OP_ADDITEMS: u8 = 0x90;
pub(crate) const OP_FROZENSET: u8 = 0x91;
pub(crate) const OP_NEWOBJ_EX: u8 = 0x92;
pub(crate) const OP_STACK_GLOBAL: u8 = 0x93;
pub(crate) const OP_MEMOIZE: u8 = 0x94;
pub(crate) const OP_FRAME: u8 = 0x95;
pub(crate) const OP_BYTEARRAY8: u8 = 0x96;

/// Memo indices below this are kept in a flat vector; replay files stay in the
/// low thousands, so sparse maps are only ever a safety net.
pub(crate) const MEMO_DENSE_LIMIT: u64 = 1 << 20;

/// Single hex digit value, or `None` for any other byte.
pub(crate) fn hex_nibble(ch: u8) -> Option<u8> {
    match ch {
        b'0'..=b'9' => Some(ch - b'0'),
        b'a'..=b'f' => Some(ch - b'a' + 10),
        b'A'..=b'F' => Some(ch - b'A' + 10),
        _ => None,
    }
}

/// Decode a 24-character hex ObjectId payload.
pub(crate) fn decode_object_id_hex(hex: &str) -> Option<[u8; 12]> {
    if hex.len() != 24 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut id = [0u8; 12];
    for slot in 0..12 {
        let hi = hex_nibble(bytes[slot * 2])?;
        let lo = hex_nibble(bytes[slot * 2 + 1])?;
        id[slot] = (hi << 4) | lo;
    }
    Some(id)
}

/// Encode a UTF-8 string as Latin-1 code points, which is what _codecs.encode
/// with the latin-1 codec produces for the 12 byte ObjectId payload.
pub(crate) fn utf8_to_latin1(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte < 0x80 {
            out.push(byte);
            index += 1;
        } else if (byte & 0xE0) == 0xC0 && index + 1 < bytes.len() {
            out.push(((byte & 0x1F) << 6) | (bytes[index + 1] & 0x3F));
            index += 2;
        } else {
            out.push(b'?');
            index += 1;
        }
    }
    out
}
