//! 回答如何书写时间、数值与路径：采用语言模型无需换算即可读懂的形式，且
//! 不出现用户自己的文件夹名。

use std::borrow::Cow;
use std::path::Path;

const MIB: f64 = 1024. * 1024.;

/// 保留一位小数：对模型而言这就是读数的有效精度，只有全精度的三分之一。
pub fn round1(value: f64) -> f64 {
    if value.is_finite() {
        (value * 10.).round() / 10.
    } else {
        0.
    }
}

pub fn mib(bytes: u64) -> f64 {
    round1(bytes as f64 / MIB)
}

/// 把每秒字节数换算为每秒 KiB。
pub fn kibps(bytes_per_second: f64) -> f64 {
    round1(bytes_per_second / 1024.)
}

/// 把 Unix 毫秒格式化为带 UTC 偏移（东向秒数）的 ISO 8601 本地时间，精确到秒：
/// `2026-12-04T14:32:05+08:00`。
pub fn iso(ms: i64, offset: i32) -> String {
    let seconds = ms.div_euclid(1000) + i64::from(offset);
    let (year, month, day) = civil(seconds.div_euclid(86_400));
    let time = seconds.rem_euclid(86_400);
    let sign = if offset < 0 { '-' } else { '+' };
    let offset = offset.unsigned_abs();
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}",
        time / 3600,
        time % 3600 / 60,
        time % 60,
        offset / 3600,
        offset % 3600 / 60,
    )
}

/// 某一时刻（Unix 毫秒）本地时间相对 UTC 的偏移（秒），含夏令时；无法判断
/// 时取 UTC。
pub fn local_offset(ms: i64) -> i32 {
    time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
        .ok()
        .and_then(|t| time::UtcOffset::local_offset_at(t).ok())
        .map_or(0, time::UtcOffset::whole_seconds)
}

/// 当前的 Unix 毫秒时间。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// 距 1970-01-01 起算的第几天的公历（proleptic Gregorian）日期。
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// 读取模型写来的时间：ISO 8601 / RFC 3339，秒或一天中的时刻可省略，日期与
/// 时间之间为 `T` 或空格。不带偏移时按本地时间处理：`offset_at` 给出某一
/// UTC 时刻的东向偏移秒数（足以区分夏令时）。`now` 为当前时间。
pub fn parse_time(text: &str, now: i64, offset_at: impl Fn(i64) -> i32) -> Option<i64> {
    use time::format_description::well_known::Rfc3339;
    let text = text.trim();
    if text.eq_ignore_ascii_case("now") {
        return Some(now);
    }
    let (date, rest) = match text.find(['T', 't', ' ']) {
        Some(at) => (&text[..at], &text[at + 1..]),
        None => (text, "00:00:00"),
    };
    let zone_at = rest
        .rfind(['Z', 'z', '+', '-'])
        .filter(|&at| at >= 5 || rest[at..].eq_ignore_ascii_case("z"));
    let (clock, zone) = match zone_at {
        Some(at) => (&rest[..at], Some(&rest[at..])),
        None => (rest, None),
    };
    let clock = match clock.matches(':').count() {
        1 => format!("{clock}:00"),
        2 => clock.to_owned(),
        _ => return None,
    };
    let parse = |zone: &str| {
        time::OffsetDateTime::parse(&format!("{date}T{clock}{zone}"), &Rfc3339)
            .ok()
            .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
    };
    match zone {
        Some(zone) => parse(&zone.to_ascii_uppercase()),
        None => {
            // 该本地时间的偏移：先按 UTC 读入，再按当时生效的偏移修正。
            let utc = parse("Z")?;
            let offset = offset_at(utc - i64::from(offset_at(utc)) * 1000);
            Some(utc - i64::from(offset) * 1000)
        }
    }
}

/// 以与已知文件夹一致的写法比较扩展驱动器路径和 UNC 路径。
fn dos_spelling(path: &str) -> Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if let Some((prefix, share)) = rest.split_at_checked(4)
            && prefix.eq_ignore_ascii_case(r"UNC\")
        {
            return Cow::Owned(format!(r"\\{share}"));
        }
        if rest.as_bytes().get(1) == Some(&b':') {
            return Cow::Borrowed(rest);
        }
    }
    Cow::Borrowed(path)
}

/// 开头为已知文件夹的路径改写为其环境变量形式（`%USERPROFILE%\…`）：该文件夹
/// 以用户账户为名。`folders` 把每个文件夹与其变量配对，较长的文件夹优先。
pub fn path(path: &str, folders: &[(String, &'static str)]) -> String {
    let path = dos_spelling(path);
    for (folder, variable) in folders {
        let folder = dos_spelling(folder);
        let folder = folder.trim_end_matches('\\');
        let Some((head, tail)) = path.split_at_checked(folder.len()) else {
            continue;
        };
        if !folder.is_empty()
            && head.eq_ignore_ascii_case(folder)
            && (tail.is_empty() || tail.starts_with('\\'))
        {
            return format!("%{variable}%{tail}");
        }
    }
    let redacted = argus_core::diagnostics::without_account(Path::new(path.as_ref()), None);
    let text = redacted.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\").or_else(|| text.strip_prefix("//"))
        && let Some((server, tail)) = unc.split_once(['\\', '/'])
        && !matches!(server, "?" | ".")
    {
        return format!(r"\\<host>\{tail}");
    }
    text.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_written_in_local_time_with_their_offset() {
        // 2026-12-04T06:32:05Z
        let ms = 1_796_365_925_000;
        assert_eq!(iso(ms, 8 * 3600), "2026-12-04T14:32:05+08:00");
        assert_eq!(iso(ms, 0), "2026-12-04T06:32:05+00:00");
        assert_eq!(iso(ms, -(5 * 3600 + 1800)), "2026-12-04T01:02:05-05:30");
        assert_eq!(iso(0, 0), "1970-01-01T00:00:00+00:00");
        // 闰日。
        assert_eq!(iso(951_782_400_000, 0), "2000-02-29T00:00:00+00:00");
    }

    #[test]
    fn times_are_read_with_or_without_offset() {
        let eight = |_| 8 * 3600;
        let ms = 1_796_365_925_000;
        assert_eq!(parse_time("2026-12-04T14:32:05+08:00", 0, eight), Some(ms));
        assert_eq!(parse_time("2026-12-04T06:32:05Z", 0, eight), Some(ms));
        assert_eq!(parse_time("2026-12-04 14:32:05", 0, eight), Some(ms));
        assert_eq!(parse_time("2026-12-04T14:32:05.000", 0, eight), Some(ms));
        assert_eq!(parse_time("2026-12-04T14:32", 0, eight), Some(ms - 5000));
        assert_eq!(
            parse_time("2026-12-04", 0, eight),
            Some(ms - (6 * 3600 + 32 * 60 + 5) * 1000 - 8 * 3600 * 1000)
        );
        assert_eq!(parse_time("now", 42, eight), Some(42));
        assert_eq!(parse_time("yesterday", 0, eight), None);
        assert_eq!(parse_time("2026-13-01T00:00:00Z", 0, eight), None);
    }

    #[test]
    fn known_folders_match_only_at_character_boundaries() {
        let folders = [(r"C:\Users\张三".to_owned(), "USERPROFILE")];
        assert_eq!(
            path(r"C:\Users\张三\工具.exe", &folders),
            r"%USERPROFILE%\工具.exe"
        );
        let outside = r"C:\软件\工具\a.exe";
        assert_eq!(path(outside, &folders), outside);
        let ascii = [(r"C:\Users\ABC".to_owned(), "USERPROFILE")];
        assert_eq!(path(outside, &ascii), outside);
    }

    #[test]
    fn known_folders_hide_the_account_in_paths() {
        let folders = vec![
            (r"C:\Users\Contoso\AppData\Local".to_owned(), "LOCALAPPDATA"),
            (r"C:\Users\Contoso".to_owned(), "USERPROFILE"),
        ];
        assert_eq!(
            path(r"c:\users\contoso\AppData\Local\Programs\app.exe", &folders),
            r"%LOCALAPPDATA%\Programs\app.exe"
        );
        assert_eq!(
            path(r"C:\Users\Contoso\Desktop\tool.exe", &folders),
            r"%USERPROFILE%\Desktop\tool.exe"
        );
        assert_eq!(
            path(r"C:\Users\Contoso2\tool.exe", &folders),
            r"C:\Users\<user>\tool.exe"
        );
        // 只有完整的文件夹名才适用环境变量替换。
        assert_eq!(
            path(
                r"D:\Data\Contoso2\x",
                &[(r"D:\Data\Contoso".into(), "LOCALAPPDATA")]
            ),
            r"D:\Data\Contoso2\x"
        );
        assert_eq!(
            path(r"\\?\C:\Users\Contoso\tool.exe", &folders),
            r"%USERPROFILE%\tool.exe"
        );
        assert_eq!(
            path(r"C:\Windows\explorer.exe", &folders),
            r"C:\Windows\explorer.exe"
        );
    }

    #[test]
    fn shared_paths_keep_the_share_and_hide_private_profile_names() {
        for (input, expected) in [
            (r"\\192.0.2.10\Apps\tool.exe", r"\\<host>\Apps\tool.exe"),
            (
                r"\\?\UNC\Contoso\Apps\Users\Contoso2\tool.exe",
                r"\\<host>\Apps\Users\<user>\tool.exe",
            ),
            (
                r"\\Contoso\Apps\Users\Public\tool.exe",
                r"\\<host>\Apps\Users\Public\tool.exe",
            ),
            (
                r"\\?\D:\Users\Contoso2\tool.exe",
                r"D:\Users\<user>\tool.exe",
            ),
        ] {
            assert_eq!(path(input, &[]), expected);
        }
    }

    #[test]
    fn quantities_keep_one_decimal() {
        assert_eq!(mib(3 * 1024 * 1024 + 512 * 1024), 3.5);
        assert_eq!(kibps(1536.), 1.5);
        assert_eq!(round1(f64::NAN), 0.);
    }
}
