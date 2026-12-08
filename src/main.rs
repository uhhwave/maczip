//! maczip — macOSの `__MACOSX` 形式（AppleDouble）を再現する小さなZIPアーカイバ。
//!
//! ZIPヘッダはバイト列を制御するために自前で書き、圧縮だけ `flate2` に任せます。
//! AppleDouble の形式は RFC 1740 の付録Bに従います。

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;

type Res<T> = Result<T, String>;

const FIXED_UNIX: u64 = 315_532_800; // 1980-01-01 00:00:00 UTC（DOS日時のエポック）
const AD_MAGIC: u32 = 0x0005_1607;
const AD_VERSION: u32 = 0x0002_0000;
const AD_RESOURCE: u32 = 2;
const AD_FINDERINFO: u32 = 9;

// ---------- 共通ユーティリティ ----------

fn crc32(data: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        t
    });
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// 日数（1970-01-01起点）から年月日を求める（Howard Hinnant の civil_from_days）。
fn ymd_from_days(z_in: i64) -> (i64, u32, u32) {
    let z = z_in + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 年月日から日数（1970-01-01起点）を求める（days_from_civil の逆変換）。
fn days_from_civil(y_in: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y_in - 1 } else { y_in };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64; // [0, 11]
    let doy = (153 * mp + 2) / 5 + (d - 1) as u64;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// UNIX時刻をDOS日時（time, date）に変換する。範囲外は端に寄せる。
fn dos_from_unix(unix: u64) -> (u16, u16) {
    let secs = unix.min(u64::MAX);
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (y, mo, d) = ymd_from_days(days);
    let y = y.clamp(1980, 2107);
    let date = (((y - 1980) as u16) << 9) | ((mo as u16) << 5) | d.min(31) as u16;
    let time = (((tod / 3600) as u16) << 11)
        | ((((tod % 3600) / 60) as u16) << 5)
        | ((tod % 60) / 2) as u16;
    (time, date)
}

/// UNIX時刻をローカル壁時計（年, 月, 日, 時, 分, 秒）に変換します。
/// DOS日時はローカル時刻で記録する決まりなので、実物のZIPに合わせるために使います。
#[cfg(windows)]
fn local_wall(unix: u64) -> Option<(i64, u32, u32, u32, u32, u32)> {
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SystemTimeFields {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    extern "system" {
        fn FileTimeToSystemTime(ft: *const FileTime, st: *mut SystemTimeFields) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            zone: *const SystemTimeFields,
            utc: *const SystemTimeFields,
            local: *mut SystemTimeFields,
        ) -> i32;
    }
    let ticks = (unix + 11_644_473_600) * 10_000_000;
    let ft = FileTime {
        low: ticks as u32,
        high: (ticks >> 32) as u32,
    };
    let mut utc = SystemTimeFields {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    if unsafe { FileTimeToSystemTime(&ft, &mut utc) } == 0 {
        return None;
    }
    let mut local = utc;
    if unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) } == 0 {
        return None;
    }
    Some((
        local.year as i64,
        local.month as u32,
        local.day as u32,
        local.hour as u32,
        local.minute as u32,
        local.second as u32,
    ))
}

#[cfg(unix)]
fn local_wall(unix: u64) -> Option<(i64, u32, u32, u32, u32, u32)> {
    #[repr(C)]
    struct Tm {
        tm_sec: i32,
        tm_min: i32,
        tm_hour: i32,
        tm_mday: i32,
        tm_mon: i32,
        tm_year: i32,
        tm_wday: i32,
        tm_yday: i32,
        tm_isdst: i32,
        tm_gmtoff: i64,
        tm_zone: *const u8,
    }
    extern "C" {
        fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
    }
    let t = unix as i64;
    let mut tm = Tm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    };
    let r = unsafe { localtime_r(&t, &mut tm) };
    if r.is_null() {
        return None;
    }
    Some((
        tm.tm_year as i64 + 1900,
        (tm.tm_mon + 1) as u32,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
    ))
}

#[cfg(not(any(windows, unix)))]
fn local_wall(_unix: u64) -> Option<(i64, u32, u32, u32, u32, u32)> {
    None
}

/// ローカル時刻でDOS日時を組み立てます。変換できない場合はUTCにフォールバックします。
fn dos_local_from_unix(unix: u64) -> (u16, u16) {
    match local_wall(unix) {
        Some((y, mo, d, h, mi, s)) => {
            let y = y.clamp(1980, 2107);
            let date = (((y - 1980) as u16) << 9)
                | ((mo.clamp(1, 12) as u16) << 5)
                | d.clamp(1, 31) as u16;
            let time =
                ((h.min(23) as u16) << 11) | ((mi.min(59) as u16) << 5) | (s.min(59) / 2) as u16;
            (time, date)
        }
        None => dos_from_unix(unix),
    }
}

fn unix_from_dos(time: u16, date: u16) -> u64 {
    let y = 1980 + ((date >> 9) & 0x7F) as i64;
    let mo = ((date >> 5) & 0x0F) as u32;
    let d = (date & 0x1F) as u32;
    let days = days_from_civil(y, mo.clamp(1, 12), d.clamp(1, 31));
    let tod = ((time >> 11) as i64) * 3600
        + (((time >> 5) & 0x3F) as i64) * 60
        + ((time & 0x1F) as i64) * 2;
    (days * 86_400 + tod).max(0) as u64
}

fn has_flag(args: &[String], names: &[&str]) -> bool {
    args.iter().any(|a| names.contains(&a.as_str()))
}

fn opt_value(args: &[String], names: &[&str]) -> Option<String> {
    for i in 0..args.len() {
        if names.contains(&args[i].as_str()) {
            return args.get(i + 1).cloned();
        }
        for n in names {
            if let Some(v) = args[i].strip_prefix(&format!("{n}=")) {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn positionals(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if ["-o", "--out", "-d", "--dest"].contains(&a.as_str()) {
            i += 2;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            out.push(a.clone());
            i += 1;
        }
    }
    out
}

fn usage() -> String {
    "使い方:\n\
     \x20 maczip create <入力> -o <出力.zip> [--store|--deflate] [--level N] [--deterministic] [--no-macosx] [--macosx-all] [--lf] [--uid N] [--gid N]\n\
     \x20 maczip inspect <入力.zip>\n\
     \x20 maczip list <入力.zip>\n\
     \x20 maczip extract <入力.zip> [-d <出力先>] [--merge|--raw]\n\
     \x20 maczip clean <入力.zip> -o <出力.zip> [--store] [--deterministic] [--remove-ds-store]"
        .to_string()
}

// ---------- ZIP書き出し ----------

struct EntryOut {
    name: String,
    data: Vec<u8>,
    is_dir: bool,
    mode: u32,
    mtime_unix: u64,
    atime_unix: u64,
    uid: u32,
    gid: u32,
}

struct WriteOpts {
    store: bool,
    deterministic: bool,
    level: u32,
    uid: Option<u32>,
    gid: Option<u32>,
}

fn deflate(data: &[u8], level: u32) -> Vec<u8> {
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(level.min(9)));
    enc.write_all(data).expect("deflate書き込み");
    enc.finish().expect("deflate完了")
}

/// Info-ZIP形式のUX拡張フィールド（ID 0x5855）: atime, mtime, uid, gid。
/// 実物のZIPサンプルで確認した形式に揃えています。
fn extra_ux(atime: u64, mtime: u64, uid: u32, gid: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(16);
    v.extend_from_slice(&0x5855u16.to_le_bytes()); // "UX"
    v.extend_from_slice(&12u16.to_le_bytes());
    v.extend_from_slice(&(atime as u32).to_le_bytes());
    v.extend_from_slice(&(mtime as u32).to_le_bytes());
    v.extend_from_slice(&(uid as u16).to_le_bytes());
    v.extend_from_slice(&(gid as u16).to_le_bytes());
    v
}

/// 中央ディレクトリ側のUXフィールドは atime/mtime の8バイトのみです（実物で確認）。
fn extra_ux_central(atime: u64, mtime: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(12);
    v.extend_from_slice(&0x5855u16.to_le_bytes());
    v.extend_from_slice(&8u16.to_le_bytes());
    v.extend_from_slice(&(atime as u32).to_le_bytes());
    v.extend_from_slice(&(mtime as u32).to_le_bytes());
    v
}

fn entry_times(e: &EntryOut, opts: &WriteOpts) -> (u64, u64, u32, u32) {
    let (atime, mtime, uid, gid) = if opts.deterministic {
        (FIXED_UNIX, FIXED_UNIX, 0, 0)
    } else {
        (e.atime_unix, e.mtime_unix, e.uid, e.gid)
    };
    (
        atime,
        mtime,
        opts.uid.unwrap_or(uid),
        opts.gid.unwrap_or(gid),
    )
}

fn parse_uid_gid(args: &[String]) -> Res<(Option<u32>, Option<u32>)> {
    let parse = |flag: &str| -> Res<Option<u32>> {
        match opt_value(args, &[flag]) {
            Some(s) => s
                .parse()
                .map(Some)
                .map_err(|_| format!("{flag} の値が不正です: {s}")),
            None => Ok(None),
        }
    };
    Ok((parse("--uid")?, parse("--gid")?))
}

/// テキストファイルらしいかを拡張子と中身から判定します（LF変換用）。
fn is_probably_text(name: &str, data: &[u8]) -> bool {
    if data.contains(&0) {
        return false;
    }
    let base = name.rsplit('/').next().unwrap_or(name);
    let ext = base
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    const BINARY_EXTS: &[&str] = &[
        "exe", "dll", "so", "dylib", "png", "jpg", "jpeg", "gif", "webp", "zip", "tar", "gz", "xz",
        "bz2", "zst", "car", "icns", "mp3", "wav", "flac", "mp4", "mov", "pdf", "class", "jar",
        "wasm", "o", "a", "bin", "dat", "ico", "woff", "woff2", "ttf", "otf",
    ];
    if BINARY_EXTS.contains(&ext.as_str()) {
        return false;
    }
    const TEXT_EXTS: &[&str] = &[
        "py", "json", "md", "txt", "sh", "bash", "zsh", "js", "ts", "tsx", "jsx", "rs", "c", "h",
        "cpp", "hpp", "java", "go", "rb", "pl", "php", "lua", "swift", "kt", "kts", "scala",
        "yaml", "yml", "toml", "ini", "cfg", "conf", "csv", "tsv", "html", "htm", "css", "xml",
        "svg", "tex", "bib", "r", "jl", "sql",
    ];
    if TEXT_EXTS.contains(&ext.as_str()) {
        return true;
    }
    // 拡張子が未知・無しの場合はUTF-8として読めて制御文字が無ければテキストとみなします。
    std::str::from_utf8(data).is_ok()
        && data
            .iter()
            .all(|&b| b == b'\t' || b == b'\n' || b == b'\r' || b >= 0x20)
}

/// CRLFと単独のCRをLFに統一します。
fn normalize_lf(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' {
            out.push(b'\n');
            if i + 1 < data.len() && data[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

fn parse_level(args: &[String]) -> Res<u32> {
    match opt_value(args, &["--level"]) {
        Some(s) => {
            let v: u32 = s
                .parse()
                .map_err(|_| format!("--level の値が不正です: {s}"))?;
            if v > 9 {
                return Err(format!("--level は0から9の範囲です: {v}"));
            }
            Ok(v)
        }
        // 実物のツールはレベル9で書くため、既定も9に揃えます。
        None => Ok(9),
    }
}

fn write_zip(path: &Path, entries: &[EntryOut], opts: &WriteOpts) -> Res<()> {
    struct Central {
        entry: usize,
        crc: u32,
        method: u16,
        comp_size: u32,
        local_offset: u64,
        flags: u16,
        version_needed: u16,
        dos_time: u16,
        dos_date: u16,
    }
    let mut out: Vec<u8> = Vec::new();
    let mut centrals: Vec<Central> = Vec::new();

    for (idx, e) in entries.iter().enumerate() {
        let (atime, mtime, uid, gid) = entry_times(e, opts);
        // シンボリックリンクは実物同様、格納のみで拡張フィールドも付けません。
        let is_link = e.mode & 0o170000 == 0o120000;
        let (method, stored): (u16, Vec<u8>) =
            if opts.store || e.is_dir || e.data.is_empty() || is_link {
                (0, e.data.clone())
            } else {
                (8, deflate(&e.data, opts.level))
            };
        let crc = crc32(&e.data);
        // 実物に倣い、圧縮エントリはデータディスクリプタ付き（フラグbit3）で書きます。
        let use_descriptor = method == 8;
        let mut flags: u16 = 0;
        if use_descriptor {
            flags |= 0x0008;
        }
        if e.name.bytes().any(|b| b >= 0x80) {
            flags |= 0x800;
        }
        let version_needed: u16 = if method == 8 { 20 } else { 10 };
        let (dos_time, dos_date) = if opts.deterministic {
            dos_from_unix(FIXED_UNIX)
        } else {
            dos_local_from_unix(mtime)
        };
        let extra = if is_link {
            Vec::new()
        } else {
            extra_ux(atime, mtime, uid, gid)
        };
        let name_bytes = e.name.as_bytes();
        let local_offset = out.len() as u64;

        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&version_needed.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        if use_descriptor {
            out.extend_from_slice(&0u32.to_le_bytes()); // CRCは後続のディスクリプタへ
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        } else {
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        }
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&extra);
        out.extend_from_slice(&stored);
        if use_descriptor {
            out.extend_from_slice(&0x0807_4B50u32.to_le_bytes()); // PK\x07\x08
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        }

        centrals.push(Central {
            entry: idx,
            crc,
            method,
            comp_size: stored.len() as u32,
            local_offset,
            flags,
            version_needed,
            dos_time,
            dos_date,
        });
    }

    let cd_start = out.len() as u64;
    for c in &centrals {
        let e = &entries[c.entry];
        let (atime, mtime, _, _) = entry_times(e, opts);
        let extra = if e.mode & 0o170000 == 0o120000 {
            Vec::new()
        } else {
            extra_ux_central(atime, mtime)
        };
        // 実物の外部属性は下位16ビットが 0x4000 になっています。
        let ext_attr: u32 = (e.mode << 16) | 0x4000;
        out.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 21).to_le_bytes()); // version made by: Unix、21は実物準拠
        out.extend_from_slice(&c.version_needed.to_le_bytes());
        out.extend_from_slice(&c.flags.to_le_bytes());
        out.extend_from_slice(&c.method.to_le_bytes());
        out.extend_from_slice(&c.dos_time.to_le_bytes());
        out.extend_from_slice(&c.dos_date.to_le_bytes());
        out.extend_from_slice(&c.crc.to_le_bytes());
        out.extend_from_slice(&c.comp_size.to_le_bytes());
        out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment
        out.extend_from_slice(&0u16.to_le_bytes()); // disk
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        out.extend_from_slice(&ext_attr.to_le_bytes());
        out.extend_from_slice(&(c.local_offset as u32).to_le_bytes());
        out.extend_from_slice(e.name.as_bytes());
        out.extend_from_slice(&extra);
    }
    let cd_size = out.len() as u64 - cd_start;

    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(centrals.len() as u16).to_le_bytes());
    out.extend_from_slice(&(centrals.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd_size as u32).to_le_bytes());
    out.extend_from_slice(&(cd_start as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());

    fs::write(path, out).map_err(|e| format!("{}を作成できません: {e}", path.display()))
}

// ---------- ZIP読み出し ----------

struct EntryIn {
    name: String,
    method: u16,
    crc: u32,
    comp_size: usize,
    uncomp_size: usize,
    local_offset: usize,
    ext_attr: u32,
    #[allow(dead_code)]
    dos_time: u16,
    #[allow(dead_code)]
    dos_date: u16,
    atime_unix: u64,
    mtime_unix: u64,
    uid: u32,
    gid: u32,
}

/// UX拡張フィールド（0x5855）を取り出します: (atime, mtime, uid, gid)
fn parse_ux_extra(extra: &[u8]) -> Option<(u64, u64, u32, u32)> {
    let mut i = 0;
    while i + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[i], extra[i + 1]]);
        let size = u16::from_le_bytes([extra[i + 2], extra[i + 3]]) as usize;
        let body = extra.get(i + 4..i + 4 + size)?;
        if tag == 0x5855 && body.len() >= 8 {
            let le32 = |o: usize| {
                u32::from_le_bytes([body[o], body[o + 1], body[o + 2], body[o + 3]]) as u64
            };
            let le16 = |o: usize| {
                if body.len() >= o + 2 {
                    u16::from_le_bytes([body[o], body[o + 1]]) as u32
                } else {
                    0
                }
            };
            return Some((le32(0), le32(4), le16(8), le16(10)));
        }
        i += 4 + size;
    }
    None
}

fn rd16(b: &[u8], off: usize) -> Res<u16> {
    b.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| "ZIPが途中で切れています".to_string())
}

fn rd32(b: &[u8], off: usize) -> Res<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| "ZIPが途中で切れています".to_string())
}

fn parse_central(zip: &[u8]) -> Res<Vec<EntryIn>> {
    // EOCDを探す（末尾のコメント分を含めて最大64KB遡る）
    let sig = [0x50u8, 0x4B, 0x05, 0x06];
    let start = zip.len().saturating_sub(65_557);
    let eocd = (start..zip.len().saturating_sub(21))
        .rev()
        .find(|&i| zip.get(i..i + 4) == Some(&sig[..]))
        .ok_or_else(|| "ZIPの終了レコードが見つかりません".to_string())?;
    let count = rd16(zip, eocd + 10)? as usize;
    if count == 0xFFFF {
        return Err("ZIP64形式には未対応です".to_string());
    }
    let mut off = rd32(zip, eocd + 16)? as usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if rd32(zip, off)? != 0x0201_4B50 {
            return Err("セントラルディレクトリの署名が一致しません".to_string());
        }
        let name_len = rd16(zip, off + 28)? as usize;
        let extra_len = rd16(zip, off + 30)? as usize;
        let comment_len = rd16(zip, off + 32)? as usize;
        let name_start = off + 46;
        let name = zip
            .get(name_start..name_start + name_len)
            .ok_or_else(|| "ZIPが途中で切れています".to_string())?;
        let extra_start = name_start + name_len;
        let extra = zip.get(extra_start..extra_start + extra_len).unwrap_or(&[]);
        let dos_time = rd16(zip, off + 12)?;
        let dos_date = rd16(zip, off + 14)?;
        let (atime_unix, mtime_unix, mut uid, mut gid) = match parse_ux_extra(extra) {
            Some((a, m, u, g)) => (a, m, u, g),
            None => (0, unix_from_dos(dos_time, dos_date), 0, 0),
        };
        let local_offset = rd32(zip, off + 42)? as usize;
        // 実物のZIPでは中央側のUXにuid/gidが無いため（8バイト）、ローカル側（12バイト）から補います。
        if uid == 0 && gid == 0 {
            if let (Ok(ln), Ok(le)) = (rd16(zip, local_offset + 26), rd16(zip, local_offset + 28)) {
                let ls = local_offset + 30 + ln as usize;
                if let Some((_, _, lu, lg)) = zip.get(ls..ls + le as usize).and_then(parse_ux_extra)
                {
                    uid = lu;
                    gid = lg;
                }
            }
        }
        entries.push(EntryIn {
            name: String::from_utf8_lossy(name).into_owned(),
            method: rd16(zip, off + 10)?,
            crc: rd32(zip, off + 16)?,
            comp_size: rd32(zip, off + 20)? as usize,
            uncomp_size: rd32(zip, off + 24)? as usize,
            local_offset,
            ext_attr: rd32(zip, off + 38)?,
            dos_time,
            dos_date,
            atime_unix,
            mtime_unix,
            uid,
            gid,
        });
        off = name_start + name_len + extra_len + comment_len;
    }
    Ok(entries)
}

fn entry_data(zip: &[u8], e: &EntryIn) -> Res<Vec<u8>> {
    if rd32(zip, e.local_offset)? != 0x0403_4B50 {
        return Err(format!("{}のローカルヘッダ署名が一致しません", e.name));
    }
    let name_len = rd16(zip, e.local_offset + 26)? as usize;
    let extra_len = rd16(zip, e.local_offset + 28)? as usize;
    let data_start = e.local_offset + 30 + name_len + extra_len;
    let comp = zip
        .get(data_start..data_start + e.comp_size)
        .ok_or_else(|| format!("{}のデータが切れています", e.name))?;
    let data: Vec<u8> = match e.method {
        0 => comp.to_vec(),
        8 => {
            let mut dec = DeflateDecoder::new(comp);
            let mut v = Vec::with_capacity(e.uncomp_size);
            dec.read_to_end(&mut v)
                .map_err(|err| format!("{}の展開に失敗: {err}", e.name))?;
            v
        }
        m => return Err(format!("{}: 未対応の圧縮方式 {m}", e.name)),
    };
    if data.len() != e.uncomp_size {
        return Err(format!("{}の展開後サイズが一致しません", e.name));
    }
    if crc32(&data) != e.crc {
        return Err(format!("{}のCRCが一致しません", e.name));
    }
    Ok(data)
}

fn read_zip(path: &Path) -> Res<(Vec<u8>, Vec<EntryIn>)> {
    let bytes = fs::read(path).map_err(|e| format!("{}を読めません: {e}", path.display()))?;
    let entries = parse_central(&bytes)?;
    Ok((bytes, entries))
}

// ---------- AppleDouble（RFC 1740付録B） ----------

struct AdEntry {
    id: u32,
    offset: usize,
    data: Vec<u8>,
}

struct MacXattr {
    name: String,
    value: Vec<u8>,
}

fn ad_parse(data: &[u8]) -> Res<Vec<AdEntry>> {
    if data.len() < 26 {
        return Err("AppleDoubleヘッダが短すぎます".to_string());
    }
    let be32 = |o: usize| u32::from_be_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]);
    if be32(0) != AD_MAGIC {
        return Err("AppleDoubleのマジックが一致しません".to_string());
    }
    let count = u16::from_be_bytes([data[24], data[25]]) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let d = 26 + i * 12;
        if d + 12 > data.len() {
            return Err("AppleDoubleのエントリ記述子が切れています".to_string());
        }
        let id = be32(d);
        let off = be32(d + 4) as usize;
        let len = be32(d + 8) as usize;
        let slice = data
            .get(off..off + len)
            .ok_or_else(|| "AppleDoubleのエントリ範囲が切れています".to_string())?;
        out.push(AdEntry {
            id,
            offset: off,
            data: slice.to_vec(),
        });
    }
    Ok(out)
}

fn ad_build(parts: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&AD_MAGIC.to_be_bytes());
    out.extend_from_slice(&AD_VERSION.to_be_bytes());
    // 実物のAppleDoubleは予約領域に "Mac OS X" の文字列が入っています。
    out.extend_from_slice(b"Mac OS X\x20\x20\x20\x20\x20\x20\x20\x20");
    out.extend_from_slice(&(parts.len() as u16).to_be_bytes());
    let mut offset = 26 + parts.len() * 12;
    for (id, data) in parts {
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += data.len();
    }
    for (_, data) in parts {
        out.extend_from_slice(data);
    }
    out
}

/// FinderInfo（エントリID 9、32バイト）。Windows上では実データが読めないため、既定ではゼロ埋めを生成します。
fn finder_info() -> Vec<u8> {
    vec![0u8; 32]
}

/// FinderInfoエントリ末尾の "ATTR" ブロックを取り出します。
/// 実物のサイドカーのバイト列から逆算したレイアウトです。
/// ATTR位置から: 署名4、予約4、総サイズ4、データ開始位置4、データ長4、予約12、件数4、
/// 以降は（データ位置4, データ長4, 名前長3, 名前+NUL）の繰り返しで、データ本体はファイル末尾側にあります。
fn parse_mac_xattrs(ad_data: &[u8], finder: &AdEntry) -> Vec<MacXattr> {
    let body = &finder.data;
    if body.len() < 34 + 36 || body[32] != 0 || body[33] != 0 || &body[34..38] != b"ATTR" {
        return Vec::new();
    }
    let be32_at = |base: &[u8], o: usize| -> Option<u32> {
        base.get(o..o + 4)
            .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };
    let attr = finder.offset + 34;
    let Some(count) = be32_at(ad_data, attr + 32) else {
        return Vec::new();
    };
    if count > 1024 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pos = attr + 36;
    for _ in 0..count {
        let (Some(value_off), Some(value_len)) = (be32_at(ad_data, pos), be32_at(ad_data, pos + 4))
        else {
            break;
        };
        let Some(nb) = ad_data.get(pos + 8..pos + 11) else {
            break;
        };
        let name_len = ((nb[0] as usize) << 16) | ((nb[1] as usize) << 8) | nb[2] as usize;
        let name_start = pos + 11;
        let Some(name_bytes) = ad_data.get(name_start..name_start + name_len) else {
            break;
        };
        let name = String::from_utf8_lossy(name_bytes)
            .trim_end_matches('\0')
            .to_string();
        let Some(value) = ad_data.get(value_off as usize..value_off as usize + value_len as usize)
        else {
            break;
        };
        out.push(MacXattr {
            name,
            value: value.to_vec(),
        });
        pos = name_start + name_len;
    }
    out
}

/// FinderInfo、拡張属性、リソースフォークからAppleDoubleファイル一式を組み立てます。
fn build_sidecar(finder: &[u8], resource: &[u8], xattrs: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut finder_data = finder.to_vec();
    finder_data.resize(32, 0);
    finder_data.truncate(32);
    if !xattrs.is_empty() {
        // エントリはID 9、ID 2の2件なので、ID 9のデータ開始位置は50になります。
        let entry9_offset = 50usize;
        let desc_len: usize = xattrs.iter().map(|(n, _)| 11 + n.len() + 1).sum();
        let values_len: usize = xattrs.iter().map(|(_, v)| v.len()).sum();
        let attr_len = 36 + desc_len + values_len;
        let entry9_len = 34 + attr_len;
        let total = entry9_offset + entry9_len + resource.len();
        let data_off = entry9_offset + 34 + 36 + desc_len;

        finder_data.extend_from_slice(&[0u8, 0]);
        finder_data.extend_from_slice(b"ATTR");
        finder_data.extend_from_slice(&0u32.to_be_bytes());
        finder_data.extend_from_slice(&(total as u32).to_be_bytes());
        finder_data.extend_from_slice(&(data_off as u32).to_be_bytes());
        finder_data.extend_from_slice(&(values_len as u32).to_be_bytes());
        finder_data.extend_from_slice(&[0u8; 12]);
        finder_data.extend_from_slice(&(xattrs.len() as u32).to_be_bytes());
        let mut off = data_off;
        for (name, value) in xattrs {
            finder_data.extend_from_slice(&(off as u32).to_be_bytes());
            finder_data.extend_from_slice(&(value.len() as u32).to_be_bytes());
            // 名前長は3バイトのビッグエンディアンです（実物のバイト列から確認）。
            finder_data.extend_from_slice(&((name.len() + 1) as u32).to_be_bytes()[1..]);
            off += value.len();
        }
        for (name, _) in xattrs {
            finder_data.extend_from_slice(name.as_bytes());
            finder_data.push(0);
        }
        for (_, value) in xattrs {
            finder_data.extend_from_slice(value);
        }
    }
    ad_build(&[
        (AD_FINDERINFO, finder_data),
        (AD_RESOURCE, resource.to_vec()),
    ])
}

fn ad_entry_name(id: u32) -> &'static str {
    match id {
        1 => "データフォーク",
        2 => "リソースフォーク",
        3 => "実名",
        4 => "コメント",
        5 => "アイコン（白黒）",
        6 => "アイコン（カラー）",
        8 => "ファイル日時",
        9 => "FinderInfo",
        10 => "Macintoshファイル情報",
        _ => "その他",
    }
}

fn finder_flag_names(flags: u16) -> Vec<&'static str> {
    const BITS: [(u16, &str); 11] = [
        (0x0001, "デスクトップ上"),
        (0x000E, "カラーラベル"),
        (0x0040, "共有アプリケーション"),
        (0x0080, "INITなし"),
        (0x0100, "初期化済み"),
        (0x0400, "カスタムアイコン"),
        (0x0800, "ステーショナリー"),
        (0x1000, "名前変更不可"),
        (0x2000, "バンドルあり"),
        (0x4000, "不可視"),
        (0x8000, "エイリアス"),
    ];
    BITS.iter()
        .filter(|(bit, _)| flags & bit != 0)
        .map(|(_, n)| *n)
        .collect()
}

fn ostype_str(b: &[u8]) -> String {
    b.iter()
        .map(|&c| {
            if (0x20..0x7F).contains(&c) {
                c as char
            } else {
                '·'
            }
        })
        .collect()
}

// ---------- 名前規則（__MACOSX / ._） ----------

/// サイドカーなら対応する通常パスを返します。そうでなければ None です。
fn appledouble_target(name: &str) -> Option<String> {
    let trimmed = name.trim_end_matches('/');
    let mut parts: Vec<&str> = trimmed.split('/').collect();
    if parts.first() == Some(&"__MACOSX") {
        parts.remove(0);
        if parts.is_empty() {
            return None;
        }
    }
    let last = parts.last()?;
    let stripped = last.strip_prefix("._")?;
    let n = parts.len();
    parts[n - 1] = stripped;
    Some(parts.join("/"))
}

fn sidecar_name(zip_name: &str) -> String {
    let trimmed = zip_name.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(idx) => {
            let (dir, file) = trimmed.split_at(idx);
            let file = file.trim_start_matches('/');
            format!("__MACOSX/{dir}/._{file}")
        }
        None => format!("__MACOSX/._{trimmed}"),
    }
}

fn is_appledouble(name: &str) -> bool {
    appledouble_target(name).is_some()
}

// ---------- 作成 ----------

struct Node {
    zip_name: String,
    source: PathBuf,
    is_dir: bool,
    is_symlink: bool,
    mode: u32,
    mtime_unix: u64,
    atime_unix: u64,
    uid: u32,
    gid: u32,
}

fn uid_gid_of(md: &fs::Metadata) -> (u32, u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (md.uid(), md.gid())
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        (0, 0)
    }
}

fn mode_of(md: &fs::Metadata, is_dir: bool, is_symlink: bool) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = md.mode();
        if m != 0 {
            return m;
        }
    }
    let _ = md;
    if is_dir {
        0o40755
    } else if is_symlink {
        0o120777
    } else {
        0o100644
    }
}

fn identity_for_skip(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir().unwrap_or_default().join(p)
    };
    let parent = abs
        .parent()
        .map(|par| fs::canonicalize(par).unwrap_or_else(|_| par.to_path_buf()))
        .unwrap_or_default();
    match abs.file_name() {
        Some(f) => parent.join(f),
        None => parent,
    }
}

fn collect_into(
    source: &Path,
    zip_name: &str,
    nodes: &mut Vec<Node>,
    skip: &Path,
    sort_children: bool,
) -> Res<()> {
    let md = fs::symlink_metadata(source)
        .map_err(|e| format!("{}を読めません: {e}", source.display()))?;
    let is_symlink = md.file_type().is_symlink();
    let is_dir = md.is_dir() && !is_symlink;
    let to_unix = |t: io::Result<SystemTime>| {
        t.ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0)
    };
    let mtime_unix = to_unix(md.modified());
    let atime_unix = to_unix(md.accessed());
    let (uid, gid) = uid_gid_of(&md);
    nodes.push(Node {
        zip_name: zip_name.to_string(),
        source: source.to_path_buf(),
        is_dir,
        is_symlink,
        mode: mode_of(&md, is_dir, is_symlink),
        mtime_unix,
        atime_unix,
        uid,
        gid,
    });
    if is_dir {
        let mut children: Vec<PathBuf> = fs::read_dir(source)
            .map_err(|e| format!("{}を開けません: {e}", source.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        // 実物はOSの読み出し順で走査します。決定的モードのときだけソートして再現性を優先します。
        if sort_children {
            children.sort_by_key(|p| p.file_name().map(|s| s.to_os_string()));
        }
        for child in children {
            if identity_for_skip(&child) == *skip {
                continue; // 出力先自身は取り込まない
            }
            let fname = child
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let child_zip = format!("{}/{fname}", zip_name.trim_end_matches('/'));
            collect_into(&child, &child_zip, nodes, skip, sort_children)?;
        }
    }
    Ok(())
}

/// NTFSの代替データストリーム `<path>:rsrc` があれば、リソースフォークとして読みます。
fn read_rsrc_ads(path: &Path) -> Option<Vec<u8>> {
    let ads = format!("{}:rsrc", path.display());
    fs::read(&ads).ok().filter(|v| !v.is_empty())
}

/// WindowsでNTFS代替データストリームを列挙します。
/// 展開時に拡張属性として書き出したストリームを、再作成時に読み戻すために使います。
#[cfg(windows)]
fn read_named_ads(path: &Path) -> Vec<(String, Vec<u8>)> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    struct Win32FindStreamData {
        stream_size: i64,
        stream_name: [u16; 260],
    }
    extern "system" {
        fn FindFirstStreamW(
            name: *const u16,
            level: i32,
            data: *mut Win32FindStreamData,
            flags: u32,
        ) -> *mut std::ffi::c_void;
        fn FindNextStreamW(handle: *mut std::ffi::c_void, data: *mut Win32FindStreamData) -> i32;
        fn FindClose(handle: *mut std::ffi::c_void) -> i32;
    }

    let wide: Vec<u16> = OsStr::encode_wide(path.as_os_str())
        .chain(std::iter::once(0))
        .collect();
    let mut data = Win32FindStreamData {
        stream_size: 0,
        stream_name: [0; 260],
    };
    let find_handle = unsafe { FindFirstStreamW(wide.as_ptr(), 0, &mut data, 0) };
    if find_handle.is_null() || find_handle as isize == -1 {
        return Vec::new();
    }
    let mut names: Vec<String> = Vec::new();
    loop {
        let len = data.stream_name.iter().position(|&c| c == 0).unwrap_or(260);
        let name = String::from_utf16_lossy(&data.stream_name[..len]);
        names.push(name);
        if unsafe { FindNextStreamW(find_handle, &mut data) } == 0 {
            break;
        }
    }
    unsafe {
        FindClose(find_handle);
    }
    let mut out = Vec::new();
    for raw_name in names {
        // FindFirstStreamW の返す名前は ":com.apple.provenance:$DATA" のような
        // 完全修飾形式なので、前後の修飾を取り除いてストリーム名だけにします。
        let name = raw_name
            .strip_suffix(":$DATA")
            .unwrap_or(&raw_name)
            .trim_start_matches(':')
            .to_string();
        if name == "$DATA" || name == "rsrc" || name.is_empty() {
            continue;
        }
        let ads_path = format!("{}:{name}", path.display());
        if let Ok(value) = fs::read(&ads_path) {
            out.push((name, value));
        }
    }
    out
}

#[cfg(not(windows))]
#[allow(dead_code)]
fn read_named_ads(_path: &Path) -> Vec<(String, Vec<u8>)> {
    Vec::new()
}

/// プラットフォームごとに拡張属性を読みます（Windowsは代替データストリーム、Unixはxattr）。
fn read_platform_xattrs(path: &Path) -> Vec<(String, Vec<u8>)> {
    #[cfg(windows)]
    {
        read_named_ads(path)
    }
    #[cfg(unix)]
    {
        read_unix_xattrs(path)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        Vec::new()
    }
}

#[cfg(unix)]
fn read_unix_xattrs(path: &Path) -> Vec<(String, Vec<u8>)> {
    use std::ffi::c_char;
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn listxattr(path: *const c_char, list: *mut c_char, size: usize) -> isize;
        fn getxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut std::ffi::c_void,
            size: usize,
        ) -> isize;
    }
    let mut cpath = path.as_os_str().as_bytes().to_vec();
    cpath.push(0);
    let size = unsafe { listxattr(cpath.as_ptr() as *const c_char, std::ptr::null_mut(), 0) };
    if size <= 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let n = unsafe {
        listxattr(
            cpath.as_ptr() as *const c_char,
            buf.as_mut_ptr() as *mut c_char,
            buf.len(),
        )
    };
    if n <= 0 {
        return Vec::new();
    }
    buf.truncate(n as usize);
    let mut out = Vec::new();
    for name in buf.split(|&b| b == 0) {
        if name.is_empty() {
            continue;
        }
        let mut cname = name.to_vec();
        cname.push(0);
        let vsize = unsafe {
            getxattr(
                cpath.as_ptr() as *const c_char,
                cname.as_ptr() as *const c_char,
                std::ptr::null_mut(),
                0,
            )
        };
        if vsize < 0 {
            continue;
        }
        let mut value = vec![0u8; vsize as usize];
        let got = unsafe {
            getxattr(
                cpath.as_ptr() as *const c_char,
                cname.as_ptr() as *const c_char,
                value.as_mut_ptr() as *mut std::ffi::c_void,
                value.len(),
            )
        };
        if got < 0 {
            continue;
        }
        value.truncate(got as usize);
        out.push((String::from_utf8_lossy(name).into_owned(), value));
    }
    out
}

#[cfg(unix)]
fn set_unix_xattr(path: &Path, name: &str, value: &[u8]) {
    use std::ffi::c_char;
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn setxattr(
            path: *const c_char,
            name: *const c_char,
            value: *const std::ffi::c_void,
            size: usize,
            options: i32,
        ) -> i32;
    }
    let mut cpath = path.as_os_str().as_bytes().to_vec();
    cpath.push(0);
    let mut cname = name.as_bytes().to_vec();
    cname.push(0);
    unsafe {
        setxattr(
            cpath.as_ptr() as *const c_char,
            cname.as_ptr() as *const c_char,
            value.as_ptr() as *const std::ffi::c_void,
            value.len(),
            0,
        );
    }
}

fn cmd_create(args: &[String]) -> Res<()> {
    let pos = positionals(args);
    let input = pos.first().ok_or_else(|| usage())?;
    let output = opt_value(args, &["-o", "--out"])
        .ok_or_else(|| format!("出力先を指定してください\n{}", usage()))?;
    let in_path = Path::new(input);
    let out_path = Path::new(&output);
    if !in_path.exists() {
        return Err(format!("入力が見つかりません: {input}"));
    }
    let root_name = in_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .or_else(|| {
            fs::canonicalize(in_path)
                .ok()
                .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "入力の名前を取得できません".to_string())?;

    let deterministic = has_flag(args, &["--deterministic"]);
    let skip = identity_for_skip(out_path);
    let mut nodes = Vec::new();
    collect_into(in_path, &root_name, &mut nodes, &skip, deterministic)?;
    let no_macosx = has_flag(args, &["--no-macosx"]);
    let macosx_all = has_flag(args, &["--macosx-all"]);

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let normalize_lf_flag = has_flag(args, &["--lf", "--normalize-lf"]);
    let mut entries: Vec<EntryOut> = Vec::new();
    let mut seen_dirs: Vec<String> = Vec::new();
    for n in &nodes {
        let zip_name = if n.is_dir {
            format!("{}/", n.zip_name.trim_end_matches('/'))
        } else {
            n.zip_name.clone()
        };
        let mut data = if n.is_dir {
            Vec::new()
        } else if n.is_symlink {
            let target = fs::read_link(&n.source)
                .map_err(|e| format!("{}を読めません: {e}", n.source.display()))?;
            target.to_string_lossy().replace('\\', "/").into_bytes()
        } else {
            fs::read(&n.source).map_err(|e| format!("{}を読めません: {e}", n.source.display()))?
        };
        if normalize_lf_flag && !n.is_dir && !n.is_symlink && is_probably_text(&n.zip_name, &data) {
            data = normalize_lf(&data);
        }
        entries.push(EntryOut {
            name: zip_name,
            data,
            is_dir: n.is_dir,
            mode: n.mode,
            mtime_unix: n.mtime_unix,
            atime_unix: n.atime_unix,
            uid: n.uid,
            gid: n.gid,
        });
        // 実物に倣い、サイドカーは対象ファイルの直後に置きます（足りない `__MACOSX`
        // のディレクトリエントリはその直前に書きます）。付与条件は、リソースフォークまたは
        // 拡張属性を持つファイルのみです。`--macosx-all` で全ファイルに付けられます。
        if no_macosx || n.is_dir || n.is_symlink {
            continue;
        }
        let mut resource = read_rsrc_ads(&n.source).unwrap_or_default();
        let mut xattrs = read_platform_xattrs(&n.source);
        if !macosx_all && resource.is_empty() && xattrs.is_empty() {
            continue;
        }
        // FinderInfoとリソースフォークは拡張属性リストから外して専用の場所へ戻します。
        let mut finder = finder_info();
        if let Some(pos) = xattrs
            .iter()
            .position(|(name, _)| name == "com.apple.FinderInfo")
        {
            finder = xattrs.remove(pos).1;
        }
        if resource.is_empty() {
            if let Some(pos) = xattrs
                .iter()
                .position(|(name, _)| name == "com.apple.ResourceFork")
            {
                resource = xattrs.remove(pos).1;
            }
        }
        let sc_name = sidecar_name(&n.zip_name);
        let parts: Vec<&str> = sc_name.split('/').collect();
        for i in 1..parts.len() {
            let dir = format!("{}/", parts[..i].join("/"));
            if !seen_dirs.contains(&dir) {
                seen_dirs.push(dir.clone());
                entries.push(EntryOut {
                    name: dir,
                    data: Vec::new(),
                    is_dir: true,
                    mode: 0o40775,
                    mtime_unix: now_unix,
                    atime_unix: now_unix,
                    uid: 0,
                    gid: 0,
                });
            }
        }
        entries.push(EntryOut {
            name: sc_name,
            data: build_sidecar(&finder, &resource, &xattrs),
            is_dir: false,
            mode: 0o100644,
            mtime_unix: n.mtime_unix,
            atime_unix: n.atime_unix,
            uid: n.uid,
            gid: n.gid,
        });
    }

    let (uid_opt, gid_opt) = parse_uid_gid(args)?;
    let opts = WriteOpts {
        store: has_flag(args, &["--store"]),
        deterministic,
        level: parse_level(args)?,
        uid: uid_opt,
        gid: gid_opt,
    };
    write_zip(out_path, &entries, &opts)?;
    println!("{output}を作成しました（{}エントリ）", entries.len());
    Ok(())
}

// ---------- 確認・一覧 ----------

fn fmt_unix(unix: u64) -> String {
    if unix == 0 {
        return "-".to_string();
    }
    let days = (unix / 86_400) as i64;
    let tod = unix % 86_400;
    let (y, mo, d) = ymd_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02} UTC",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

fn cmd_inspect(args: &[String]) -> Res<()> {
    let pos = positionals(args);
    let input = pos.first().ok_or_else(|| usage())?;
    let (zip, entries) = read_zip(Path::new(input))?;
    let mut ad_count = 0usize;
    println!("{}: {}エントリ", input, entries.len());
    for e in &entries {
        let data = entry_data(&zip, e)?; // CRCもここで検証します
        if let Some(target) = appledouble_target(&e.name) {
            ad_count += 1;
            println!("{} -> 対象: {}", e.name, target);
            match ad_parse(&data) {
                Ok(parts) => {
                    for p in &parts {
                        match p.id {
                            AD_FINDERINFO if p.data.len() >= 16 => {
                                let flags = u16::from_be_bytes([p.data[8], p.data[9]]);
                                let names = finder_flag_names(flags);
                                println!(
                                    "    FinderInfo: タイプ=\"{}\" 作成者=\"{}\" フラグ=0x{flags:04X}{}",
                                    ostype_str(&p.data[0..4]),
                                    ostype_str(&p.data[4..8]),
                                    if names.is_empty() { String::new() } else { format!("（{}）", names.join("、")) }
                                );
                                for x in parse_mac_xattrs(&data, p) {
                                    if x.value.len() <= 64 {
                                        let hex: String =
                                            x.value.iter().map(|b| format!("{b:02x}")).collect();
                                        println!(
                                            "    拡張属性: {} = {}バイト ({hex})",
                                            x.name,
                                            x.value.len()
                                        );
                                    } else {
                                        println!(
                                            "    拡張属性: {} = {}バイト",
                                            x.name,
                                            x.value.len()
                                        );
                                    }
                                }
                            }
                            AD_RESOURCE => println!("    リソースフォーク: {}バイト", p.data.len()),
                            id => println!(
                                "    {}: {}バイト（エントリID {id}）",
                                ad_entry_name(id),
                                p.data.len()
                            ),
                        }
                    }
                }
                Err(err) => println!("    AppleDoubleとして解析できません: {err}"),
            }
        } else {
            println!("{} ({}バイト)", e.name, e.uncomp_size);
            let mode = e.ext_attr >> 16;
            if mode != 0 || e.mtime_unix != 0 {
                println!(
                    "    モード=0o{mode:o} uid={} gid={} 更新={} 参照={}",
                    e.uid,
                    e.gid,
                    fmt_unix(e.mtime_unix),
                    fmt_unix(e.atime_unix)
                );
            }
        }
    }
    // 対応する通常ファイルの無いサイドカーを警告します。
    let all_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    for e in &entries {
        if let Some(target) = appledouble_target(&e.name) {
            if !all_names.contains(&target.as_str()) {
                println!("警告: 対象の無いサイドカーです: {}", e.name);
            }
        }
    }
    println!("AppleDoubleサイドカー: {ad_count}件");
    if ad_count == 0 {
        println!("__MACOSX は含まれていません");
    }
    Ok(())
}

fn cmd_list(args: &[String]) -> Res<()> {
    let pos = positionals(args);
    let input = pos.first().ok_or_else(|| usage())?;
    let (_, entries) = read_zip(Path::new(input))?;
    for e in &entries {
        println!("{}\t{}", e.name, e.uncomp_size);
    }
    Ok(())
}

// ---------- 展開 ----------

fn safe_join(dest: &Path, zip_name: &str) -> Res<PathBuf> {
    let mut out = dest.to_path_buf();
    for comp in zip_name.split('/') {
        match comp {
            "" | "." => {}
            ".." => return Err(format!("危険なパスを検出しました: {zip_name}")),
            c => {
                if c.contains(':') {
                    return Err(format!("危険な名前を検出しました: {zip_name}"));
                }
                out.push(c);
            }
        }
    }
    // ドライブレター等のprefixが混入していないことを念のため確認
    if out.components().any(|c| matches!(c, Component::Prefix(_))) && !dest.is_absolute() {
        return Err(format!("危険なパスを検出しました: {zip_name}"));
    }
    Ok(out)
}

/// Windowsでディレクトリの時刻を設定します（通常のファイルを開く方法では設定できません）。
#[cfg(windows)]
fn set_file_times_windows_dir(path: &Path, atime: u64, mtime: u64) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const std::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn SetFileTime(
            handle: *mut std::ffi::c_void,
            creation: *const FileTime,
            access: *const FileTime,
            write: *const FileTime,
        ) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    fn to_ft(unix: u64) -> FileTime {
        let ticks = (unix + 11_644_473_600) * 10_000_000;
        FileTime {
            low: ticks as u32,
            high: (ticks >> 32) as u32,
        }
    }
    let wide: Vec<u16> = OsStr::encode_wide(path.as_os_str())
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0x0000_0100, // FILE_WRITE_ATTRIBUTES
            0x0000_0007, // FILE_SHARE_READ | WRITE | DELETE
            std::ptr::null(),
            3,           // OPEN_EXISTING
            0x0200_0000, // FILE_FLAG_BACKUP_SEMANTICS
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle as isize == -1 {
        return false;
    }
    let a_ft = to_ft(atime);
    let m_ft = to_ft(mtime);
    let a_ptr = if atime > 0 {
        &a_ft as *const FileTime
    } else {
        std::ptr::null()
    };
    let m_ptr = if mtime > 0 {
        &m_ft as *const FileTime
    } else {
        std::ptr::null()
    };
    let ok = unsafe { SetFileTime(handle, std::ptr::null(), a_ptr, m_ptr) } != 0;
    unsafe {
        CloseHandle(handle);
    }
    ok
}

#[cfg(not(windows))]
fn set_file_times_windows_dir(_path: &Path, _atime: u64, _mtime: u64) -> bool {
    false
}

fn preserve_times(path: &Path, atime: u64, mtime: u64) {
    if atime == 0 && mtime == 0 {
        return;
    }
    let is_dir = fs::symlink_metadata(path)
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if is_dir && set_file_times_windows_dir(path, atime, mtime) {
        return;
    }
    // ディレクトリは書き込みオープンできないことがあるため、読み取りオープンも試します。
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .or_else(|_| fs::OpenOptions::new().read(true).open(path));
    let Ok(file) = file else {
        return;
    };
    let mut times = fs::FileTimes::new();
    if mtime > 0 {
        times = times.set_modified(UNIX_EPOCH + Duration::from_secs(mtime));
    }
    if atime > 0 {
        times = times.set_accessed(UNIX_EPOCH + Duration::from_secs(atime));
    }
    let _ = file.set_times(times);
}

fn cmd_extract(args: &[String]) -> Res<()> {
    let pos = positionals(args);
    let input = pos.first().ok_or_else(|| usage())?;
    let dest = PathBuf::from(opt_value(args, &["-d", "--dest"]).unwrap_or_else(|| ".".to_string()));
    let raw = has_flag(args, &["--raw"]);
    let (zip, entries) = read_zip(Path::new(input))?;
    let mut written = 0usize;
    let mut dir_times: Vec<(PathBuf, u64, u64, u32)> = Vec::new();
    let mut pending_links: Vec<(String, PathBuf, String)> = Vec::new();
    // マージ用のサイドカーを先に集めておきます（順序は問いません）
    let mut pending: Vec<(&EntryIn, String, Vec<u8>)> = Vec::new();
    for e in &entries {
        if !raw {
            if let Some(target) = appledouble_target(&e.name) {
                pending.push((e, target, entry_data(&zip, e)?));
                continue;
            }
            if e.name.starts_with("__MACOSX/") {
                continue; // サイドカー用ディレクトリエントリはマージ時に書き出しません
            }
        } else if is_appledouble(&e.name) {
            // --raw ではそのまま通常ファイルとして書き出します
        }
        let data = entry_data(&zip, e)?;
        let out_path = safe_join(&dest, &e.name)?;
        if e.name.ends_with('/') || out_path.is_dir() && e.uncomp_size == 0 && e.name.ends_with('/')
        {
            fs::create_dir_all(&out_path)
                .map_err(|err| format!("{}を作成できません: {err}", out_path.display()))?;
            dir_times.push((
                out_path.clone(),
                e.atime_unix,
                e.mtime_unix,
                e.ext_attr >> 16,
            ));
        } else {
            if let Some(parent) = out_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if !raw && (e.ext_attr >> 16) & 0o170000 == 0o120000 {
                // シンボリックリンクは本体がそろってから作ります（リンク先の判定のため）。
                pending_links.push((
                    e.name.clone(),
                    out_path.clone(),
                    String::from_utf8_lossy(&data).into_owned(),
                ));
                written += 1;
                continue;
            }
            fs::write(&out_path, &data)
                .map_err(|err| format!("{}を書き出せません: {err}", out_path.display()))?;
            preserve_times(&out_path, e.atime_unix, e.mtime_unix);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = e.ext_attr >> 16;
                if mode != 0 {
                    let _ =
                        fs::set_permissions(&out_path, fs::Permissions::from_mode(mode & 0o7777));
                }
            }
            written += 1;
        }
    }
    if !raw {
        for (entry, target, ad) in &pending {
            if let Ok(parts) = ad_parse(ad) {
                for p in &parts {
                    if p.id == AD_FINDERINFO {
                        #[cfg(windows)]
                        {
                            // 中身のあるFinderInfoだけを代替データストリームとして保存します。
                            if p.data.len() >= 32 && p.data[..32].iter().any(|b| *b != 0) {
                                if let Ok(out_path) = safe_join(&dest, target) {
                                    let ads =
                                        format!("{}:com.apple.FinderInfo", out_path.display());
                                    let _ = fs::write(&ads, &p.data[..32]);
                                }
                            }
                            for x in parse_mac_xattrs(ad, p) {
                                if !x.name.contains(':') && !x.name.contains('/') {
                                    if let Ok(out_path) = safe_join(&dest, target) {
                                        let ads = format!("{}:{}", out_path.display(), x.name);
                                        let _ = fs::write(&ads, &x.value);
                                    }
                                }
                            }
                        }
                        #[cfg(unix)]
                        {
                            if let Ok(out_path) = safe_join(&dest, target) {
                                if p.data.len() >= 32 {
                                    set_unix_xattr(
                                        &out_path,
                                        "com.apple.FinderInfo",
                                        &p.data[..32],
                                    );
                                }
                                for x in parse_mac_xattrs(ad, p) {
                                    set_unix_xattr(&out_path, &x.name, &x.value);
                                }
                            }
                        }
                        #[cfg(not(any(windows, unix)))]
                        {
                            let _ = parse_mac_xattrs(ad, p);
                        }
                    }
                    if p.id == AD_RESOURCE && !p.data.is_empty() {
                        #[cfg(windows)]
                        {
                            let out_path = safe_join(&dest, target)?;
                            let ads = format!("{}:rsrc", out_path.display());
                            let _ = fs::write(&ads, &p.data);
                        }
                        #[cfg(unix)]
                        {
                            if let Ok(out_path) = safe_join(&dest, target) {
                                set_unix_xattr(&out_path, "com.apple.ResourceFork", &p.data);
                            }
                        }
                        #[cfg(not(any(windows, unix)))]
                        {
                            let _ = (target, &p.data);
                        }
                    }
                }
            }
            // 代替データストリームへの書き出しで時刻が更新されるため、最後に再適用します。
            if let Ok(out_path) = safe_join(&dest, target) {
                preserve_times(&out_path, entry.atime_unix, entry.mtime_unix);
            }
        }
        println!(
            "{}件のファイルを展開しました（サイドカー{}件をマージ）",
            written,
            pending.len()
        );
    } else {
        println!("{written}件のエントリをそのまま展開しました");
    }
    if !pending_links.is_empty() {
        let normalize = |parent: &str, target: &str| -> String {
            let mut stack: Vec<&str> = Vec::new();
            for c in parent.split('/').chain(target.split('/')) {
                match c {
                    "" | "." => {}
                    ".." => {
                        stack.pop();
                    }
                    other => stack.push(other),
                }
            }
            stack.join("/")
        };
        let all_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        for (zip_name, out_path, target_text) in &pending_links {
            if let Some(parent) = out_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::symlink_metadata(out_path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                let _ = fs::remove_file(out_path);
            }
            let parent_zip = zip_name.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            let mut resolved = normalize(parent_zip, target_text);
            for _ in 0..40 {
                let mut substituted = false;
                for (lname, _, ltarget) in &pending_links {
                    if resolved == *lname || resolved.starts_with(&format!("{lname}/")) {
                        let rest = resolved[lname.len()..].trim_start_matches('/');
                        let lparent = lname.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                        let base = normalize(lparent, ltarget);
                        let combined = if rest.is_empty() {
                            base
                        } else {
                            format!("{base}/{rest}")
                        };
                        resolved = normalize("", &combined);
                        substituted = true;
                        break;
                    }
                }
                if !substituted {
                    break;
                }
            }
            let is_dir_target = all_names.iter().any(|n| {
                n.trim_end_matches('/') == resolved || n.starts_with(&format!("{resolved}/"))
            });
            let _ = is_dir_target;
            #[allow(unused_variables)]
            let created = {
                #[cfg(windows)]
                {
                    let target_path = Path::new(target_text);
                    if is_dir_target {
                        std::os::windows::fs::symlink_dir(target_path, out_path).is_ok()
                    } else {
                        std::os::windows::fs::symlink_file(target_path, out_path).is_ok()
                    }
                }
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(target_text, out_path).is_ok()
                }
                #[cfg(not(any(windows, unix)))]
                {
                    false
                }
            };
            if !created {
                let _ = fs::write(out_path, target_text.as_bytes());
            }
        }
    }
    // ディレクトリの時刻は中身を作り終えてから、深い階層順に適用します。
    dir_times.sort_by_key(|(p, _, _, _)| std::cmp::Reverse(p.components().count()));
    for (path, atime, mtime, mode) in &dir_times {
        let _ = mode;
        preserve_times(path, *atime, *mtime);
        #[cfg(unix)]
        if *mode != 0 {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777));
        }
    }
    Ok(())
}

// ---------- クリーン ----------

fn cmd_clean(args: &[String]) -> Res<()> {
    let pos = positionals(args);
    let input = pos.first().ok_or_else(|| usage())?;
    let output = opt_value(args, &["-o", "--out"])
        .ok_or_else(|| format!("出力先を指定してください\n{}", usage()))?;
    let remove_ds_store = has_flag(args, &["--remove-ds-store"]);
    let (zip, entries) = read_zip(Path::new(input))?;
    let mut out_entries: Vec<EntryOut> = Vec::new();
    let mut removed = 0usize;
    for e in &entries {
        let base = e
            .name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("");
        if is_appledouble(&e.name)
            || e.name.starts_with("__MACOSX/")
            || (remove_ds_store && base == ".DS_Store")
        {
            removed += 1;
            continue;
        }
        let data = entry_data(&zip, e)?;
        let is_dir = e.name.ends_with('/');
        let mode = {
            let m = e.ext_attr >> 16;
            if m != 0 {
                m
            } else if is_dir {
                0o40755
            } else {
                0o100644
            }
        };
        out_entries.push(EntryOut {
            name: e.name.clone(),
            data,
            is_dir,
            mode,
            mtime_unix: e.mtime_unix,
            atime_unix: e.atime_unix,
            uid: e.uid,
            gid: e.gid,
        });
    }
    let (uid_opt, gid_opt) = parse_uid_gid(args)?;
    let opts = WriteOpts {
        store: has_flag(args, &["--store"]),
        deterministic: has_flag(args, &["--deterministic"]),
        level: parse_level(args)?,
        uid: uid_opt,
        gid: gid_opt,
    };
    write_zip(Path::new(&output), &out_entries, &opts)?;
    println!("{output}を作成しました（{}件を除去）", removed);
    Ok(())
}

// ---------- メイン ----------

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || has_flag(&args[..1], &["-h", "--help", "help"]) {
        println!("{}", usage());
        return;
    }
    let cmd = args[0].as_str();
    let rest = &args[1..];
    let result: Res<()> = match cmd {
        "create" => cmd_create(rest),
        "inspect" | "verify" => cmd_inspect(rest),
        "list" | "ls" => cmd_list(rest),
        "extract" => cmd_extract(rest),
        "clean" => cmd_clean(rest),
        _ => Err(format!("不明なサブコマンドです: {cmd}\n{}", usage())),
    };
    if let Err(e) = result {
        eprintln!("エラー: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// 実物のZIPに含まれていたサイドカー（163バイト）。
    const REAL_BUN_SIDECAR_HEX: &str = "00051607000200004d6163204f5320582020202020202020000200000009000000320000007100000002000000a300000000000000000000000000000000000000000000000000000000000000000000000000004154545200000000000000a3000000980000000b00000000000000000000000000000001000000980000000b000015636f6d2e6170706c652e70726f76656e616e636500010200fa7475fba7e17331";

    #[test]
    fn real_sidecar_xattr_is_parsed() {
        let ad = from_hex(REAL_BUN_SIDECAR_HEX);
        assert_eq!(ad.len(), 163);
        assert_eq!(&ad[8..24], b"Mac OS X        ");
        let parts = ad_parse(&ad).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].id, AD_FINDERINFO);
        assert_eq!(parts[0].data.len(), 113);
        assert_eq!(parts[1].id, AD_RESOURCE);
        assert_eq!(parts[1].data.len(), 0);

        let xattrs = parse_mac_xattrs(&ad, &parts[0]);
        assert_eq!(xattrs.len(), 1);
        assert_eq!(xattrs[0].name, "com.apple.provenance");
        assert_eq!(xattrs[0].value, from_hex("010200fa7475fba7e17331"));
    }

    #[test]
    fn ux_extra_central_and_local_shapes() {
        // ローカル側は12バイト（atime, mtime, uid, gid）、中央側は8バイト（atime, mtimeのみ）
        let local = extra_ux(111, 222, 502, 20);
        assert_eq!(parse_ux_extra(&local), Some((111, 222, 502, 20)));
        let central = extra_ux_central(111, 222);
        assert_eq!(parse_ux_extra(&central), Some((111, 222, 0, 0)));
    }

    #[test]
    fn build_sidecar_reconstructs_real_bytes() {
        let value = from_hex("010200fa7475fba7e17331");
        let built = build_sidecar(
            &[0u8; 32],
            &[],
            &[("com.apple.provenance".to_string(), value)],
        );
        assert_eq!(built, from_hex(REAL_BUN_SIDECAR_HEX));
    }
}
