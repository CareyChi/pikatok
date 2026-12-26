//! 只读取明确指定的 protobuf 线格式数值，不解码未知消息内容。
use rusqlite::Connection;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::ValueRef;

const MAX_MESSAGE: usize = 64 * 1024 * 1024;
const MAX_DEPTH: usize = 8;
const MAX_FIELD: u32 = (1 << 29) - 1;

#[derive(Clone, Copy)]
enum Wire<'a> {
    UInt(u64),
    Bytes(&'a [u8]),
    Fixed,
}

fn varint(input: &mut &[u8]) -> Result<u64, ()> {
    let mut out = 0;
    for shift in (0..=63).step_by(7) {
        let (&byte, rest) = input.split_first().ok_or(())?;
        *input = rest;
        if shift == 63 && byte > 1 {
            return Err(());
        }
        out |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(out);
        }
    }
    Err(())
}

fn take<'a>(input: &mut &'a [u8], size: usize) -> Result<&'a [u8], ()> {
    let (value, rest) = input.split_at_checked(size).ok_or(())?;
    *input = rest;
    Ok(value)
}

fn field(mut message: &[u8], number: u32) -> Result<Option<Wire<'_>>, ()> {
    let mut found = None;
    while !message.is_empty() {
        let tag = varint(&mut message)?;
        let id = u32::try_from(tag >> 3).map_err(|_| ())?;
        if id == 0 || id > MAX_FIELD {
            return Err(());
        }
        let value = match tag & 7 {
            0 => Wire::UInt(varint(&mut message)?),
            1 => {
                take(&mut message, 8)?;
                Wire::Fixed
            }
            2 => {
                let size = usize::try_from(varint(&mut message)?).map_err(|_| ())?;
                Wire::Bytes(take(&mut message, size)?)
            }
            5 => {
                take(&mut message, 4)?;
                Wire::Fixed
            }
            _ => return Err(()),
        };
        if id == number && found.replace(value).is_some() {
            return Err(());
        }
    }
    Ok(found)
}

fn locate<'a>(mut message: &'a [u8], path: &str) -> Result<Option<Wire<'a>>, ()> {
    if message.len() > MAX_MESSAGE {
        return Err(());
    }
    let mut numbers = [0; MAX_DEPTH];
    let mut length = 0;
    for part in path.split('.') {
        if length == MAX_DEPTH
            || part.is_empty()
            || !part.bytes().all(|byte| byte.is_ascii_digit())
            || part.starts_with('0')
        {
            return Err(());
        }
        let number = part.parse::<u32>().map_err(|_| ())?;
        if !(1..=MAX_FIELD).contains(&number) {
            return Err(());
        }
        numbers[length] = number;
        length += 1;
    }
    for (index, number) in numbers[..length].iter().enumerate() {
        let value = field(message, *number)?;
        if index + 1 == length {
            return Ok(value);
        }
        match value {
            Some(Wire::Bytes(bytes)) => message = bytes,
            Some(_) => return Err(()),
            None => return Ok(None),
        }
    }
    Err(())
}

fn select<'a>(ctx: &'a Context<'_>) -> Result<Option<Wire<'a>>, ()> {
    let ValueRef::Blob(message) = ctx.get_raw(0) else {
        return Err(());
    };
    let ValueRef::Text(path) = ctx.get_raw(1) else {
        return Err(());
    };
    locate(message, std::str::from_utf8(path).map_err(|_| ())?)
}

fn uint(value: Option<Wire<'_>>) -> Result<Option<i64>, ()> {
    match value {
        Some(Wire::UInt(value)) => Ok(Some(i64::try_from(value).map_err(|_| ())?)),
        Some(_) => Err(()),
        None => Ok(None),
    }
}

fn duration(value: Option<Wire<'_>>) -> Result<Option<i64>, ()> {
    let message = match value {
        Some(Wire::Bytes(bytes)) => bytes,
        Some(_) => return Err(()),
        None => return Ok(None),
    };
    let seconds = uint(field(message, 1)?)?.unwrap_or(0);
    let nanos = uint(field(message, 2)?)?.unwrap_or(0);
    if nanos >= 1_000_000_000 {
        return Err(());
    }
    Ok(Some(
        seconds
            .checked_mul(1_000_000_000)
            .and_then(|s| s.checked_add(nanos))
            .ok_or(())?,
    ))
}

/// 不返回原始 BLOB 或字符串；非法或无法可靠读取的值为 SQL NULL。
pub(crate) fn register(conn: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    conn.create_scalar_function("pikatok_proto_has", 2, flags, |ctx| {
        Ok(select(ctx).ok().map(|value| i64::from(value.is_some())))
    })?;
    conn.create_scalar_function("pikatok_proto_u64", 2, flags, |ctx| {
        Ok(select(ctx).and_then(uint).ok().flatten())
    })?;
    conn.create_scalar_function("pikatok_proto_duration_ns", 2, flags, |ctx| {
        Ok(select(ctx).and_then(duration).ok().flatten())
    })?;
    conn.create_scalar_function("pikatok_proto_text_eq", 3, flags, |ctx| {
        let result = match (select(ctx), ctx.get_raw(2)) {
            (Ok(Some(Wire::Bytes(value))), ValueRef::Text(expected)) => std::str::from_utf8(value)
                .ok()
                .zip(std::str::from_utf8(expected).ok())
                .map(|(a, b)| i64::from(a == b)),
            _ => None,
        };
        Ok(result)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constrained_projection_rejects_invalid_or_ambiguous_paths() {
        let conn = Connection::open_in_memory().unwrap();
        register(&conn).unwrap();
        let query = |sql: &str| {
            conn.query_row(sql, [], |r| r.get::<_, Option<i64>>(0))
                .unwrap()
        };
        // 虚构消息：字段 9 的子消息含字段 2 = 7。
        assert_eq!(
            query("SELECT pikatok_proto_u64(X'4A021007','9.2')"),
            Some(7)
        );
        assert_eq!(
            query("SELECT pikatok_proto_has(X'4A021007','9.3')"),
            Some(0)
        );
        assert_eq!(query("SELECT pikatok_proto_has(X'4A031007','9.3')"), None);
        assert_eq!(
            query("SELECT pikatok_proto_has(X'4A0410071008','9.2')"),
            None
        );
        assert_eq!(query("SELECT pikatok_proto_u64(X'4A021007','9.02')"), None);
        assert_eq!(
            query("SELECT pikatok_proto_u64(X'08FFFFFFFFFFFFFFFFFF01','1')"),
            None
        );
        assert_eq!(
            query("SELECT pikatok_proto_text_eq(X'1A03616263','3','abc')"),
            Some(1)
        );
        assert_eq!(
            query("SELECT pikatok_proto_text_eq(X'1A01FF','3','a')"),
            None
        );
        assert_eq!(
            query("SELECT pikatok_proto_duration_ns(X'4A0408021003','9')"),
            Some(2_000_000_003)
        );
        assert_eq!(
            query("SELECT pikatok_proto_duration_ns(X'4A00','9')"),
            Some(0)
        );
        assert_eq!(
            query("SELECT pikatok_proto_duration_ns(X'4A020803','8')"),
            None
        );
    }
}
