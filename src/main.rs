//! maczip — macOSの `__MACOSX` 形式（AppleDouble）を再現する小さなZIPアーカイバ。
//!
//! ZIPヘッダはバイト列を制御するために自前で書き、圧縮だけ `flate2` に任せます。
//! AppleDouble の形式は RFC 1740 の付録Bに従います。

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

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
     \x20 maczip create <入力> -o <出力.zip> [--store|--deflate] [--deterministic] [--no-macosx]\n\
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
}

struct WriteOpts {
    store: bool,
    deterministic: bool,
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).expect("deflate書き込み");
    enc.finish().expect("deflate完了")
}

fn extra_ut(mtime: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(9);
    v.extend_from_slice(&0x5455u16.to_le_bytes()); // UT
    v.extend_from_slice(&5u16.to_le_bytes());
    v.push(1); // mtime のみ
    v.extend_from_slice(&(mtime as u32).to_le_bytes());
    v
}

fn write_zip(path: &Path, entries: &[EntryOut], opts: &WriteOpts) -> Res<()> {
    struct Central {
        entry: usize,
        crc: u32,
        method: u16,
        comp_size: u32,
        local_offset: u64,
        flags: u16,
        dos_time: u16,
        dos_date: u16,
    }
    let mut out: Vec<u8> = Vec::new();
    let mut centrals: Vec<Central> = Vec::new();

    for (idx, e) in entries.iter().enumerate() {
        let mtime = if opts.deterministic {
            FIXED_UNIX
        } else {
            e.mtime_unix
        };
        let (method, stored): (u16, Vec<u8>) = if opts.store || e.is_dir || e.data.is_empty() {
            (0, e.data.clone())
        } else {
            (8, deflate(&e.data))
        };
        let crc = crc32(&e.data);
        let flags: u16 = if e.name.bytes().any(|b| b >= 0x80) {
            0x800
        } else {
            0
        };
        let (dos_time, dos_date) = dos_from_unix(mtime);
        let extra = extra_ut(mtime);
        let name_bytes = e.name.as_bytes();
        let local_offset = out.len() as u64;

        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // バージョン（下限）
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&extra);
        out.extend_from_slice(&stored);

        centrals.push(Central {
            entry: idx,
            crc,
            method,
            comp_size: stored.len() as u32,
            local_offset,
            flags,
            dos_time,
            dos_date,
        });
    }

    let cd_start = out.len() as u64;
    for c in &centrals {
        let e = &entries[c.entry];
        let mtime = if opts.deterministic {
            FIXED_UNIX
        } else {
            e.mtime_unix
        };
        let extra = extra_ut(mtime);
        let ext_attr: u32 = (e.mode << 16) | if e.is_dir { 0x10 } else { 0 };
        out.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        out.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes()); // version made by: Unix
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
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
    dos_time: u16,
    dos_date: u16,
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
        entries.push(EntryIn {
            name: String::from_utf8_lossy(name).into_owned(),
            method: rd16(zip, off + 10)?,
            crc: rd32(zip, off + 16)?,
            comp_size: rd32(zip, off + 20)? as usize,
            uncomp_size: rd32(zip, off + 24)? as usize,
            local_offset: rd32(zip, off + 42)? as usize,
            ext_attr: rd32(zip, off + 38)?,
            dos_time: rd16(zip, off + 12)?,
            dos_date: rd16(zip, off + 14)?,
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
    data: Vec<u8>,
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
            data: slice.to_vec(),
        });
    }
    Ok(out)
}

fn ad_build(parts: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&AD_MAGIC.to_be_bytes());
    out.extend_from_slice(&AD_VERSION.to_be_bytes());
    out.extend_from_slice(&[0u8; 16]);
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

/// FinderInfo（エントリID 9、32バイト）。Windows上では実データが読めないためゼロ埋めを生成します。
fn finder_info() -> Vec<u8> {
    vec![0u8; 32]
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
        (0x0040, "共有アプリ"),
        (0x0080, "INITなし"),
        (0x0100, "初期化済み"),
        (0x0400, "カスタムアイコン"),
        (0x0800, "定型ファイル"),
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

fn collect_into(source: &Path, zip_name: &str, nodes: &mut Vec<Node>, skip: &Path) -> Res<()> {
    let md = fs::symlink_metadata(source)
        .map_err(|e| format!("{}を読めません: {e}", source.display()))?;
    let is_symlink = md.file_type().is_symlink();
    let is_dir = md.is_dir() && !is_symlink;
    let mtime_unix = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    nodes.push(Node {
        zip_name: zip_name.to_string(),
        source: source.to_path_buf(),
        is_dir,
        is_symlink,
        mode: mode_of(&md, is_dir, is_symlink),
        mtime_unix,
    });
    if is_dir {
        let mut children: Vec<PathBuf> = fs::read_dir(source)
            .map_err(|e| format!("{}を開けません: {e}", source.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        children.sort_by_key(|p| p.file_name().map(|s| s.to_os_string()));
        for child in children {
            if identity_for_skip(&child) == *skip {
                continue; // 出力先自身は取り込まない
            }
            let fname = child
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let child_zip = format!("{}/{fname}", zip_name.trim_end_matches('/'));
            collect_into(&child, &child_zip, nodes, skip)?;
        }
    }
    Ok(())
}

/// NTFSの代替データストリーム `<path>:rsrc` があれば、リソースフォークとして読みます。
fn read_rsrc_ads(path: &Path) -> Option<Vec<u8>> {
    let ads = format!("{}:rsrc", path.display());
    fs::read(&ads).ok().filter(|v| !v.is_empty())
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

    let skip = identity_for_skip(out_path);
    let mut nodes = Vec::new();
    collect_into(in_path, &root_name, &mut nodes, &skip)?;
    let no_macosx = has_flag(args, &["--no-macosx"]);

    let mut entries: Vec<EntryOut> = Vec::new();
    for n in &nodes {
        let zip_name = if n.is_dir {
            format!("{}/", n.zip_name.trim_end_matches('/'))
        } else {
            n.zip_name.clone()
        };
        let data = if n.is_dir {
            Vec::new()
        } else if n.is_symlink {
            let target = fs::read_link(&n.source)
                .map_err(|e| format!("{}を読めません: {e}", n.source.display()))?;
            target.to_string_lossy().replace('\\', "/").into_bytes()
        } else {
            fs::read(&n.source).map_err(|e| format!("{}を読めません: {e}", n.source.display()))?
        };
        entries.push(EntryOut {
            name: zip_name,
            data,
            is_dir: n.is_dir,
            mode: n.mode,
            mtime_unix: n.mtime_unix,
        });
    }
    if !no_macosx {
        for n in &nodes {
            let mut parts: Vec<(u32, Vec<u8>)> = vec![(AD_FINDERINFO, finder_info())];
            if !n.is_dir {
                if let Some(rsrc) = read_rsrc_ads(&n.source) {
                    parts.push((AD_RESOURCE, rsrc));
                }
            }
            let ad = ad_build(&parts);
            entries.push(EntryOut {
                name: sidecar_name(&n.zip_name),
                data: ad,
                is_dir: false,
                mode: 0o100644,
                mtime_unix: n.mtime_unix,
            });
        }
    }

    let opts = WriteOpts {
        store: has_flag(args, &["--store"]),
        deterministic: has_flag(args, &["--deterministic"]),
    };
    write_zip(out_path, &entries, &opts)?;
    println!("{output}を作成しました（{}エントリ）", entries.len());
    Ok(())
}

// ---------- 確認・一覧 ----------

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

fn cmd_extract(args: &[String]) -> Res<()> {
    let pos = positionals(args);
    let input = pos.first().ok_or_else(|| usage())?;
    let dest = PathBuf::from(opt_value(args, &["-d", "--dest"]).unwrap_or_else(|| ".".to_string()));
    let raw = has_flag(args, &["--raw"]);
    let (zip, entries) = read_zip(Path::new(input))?;
    let mut written = 0usize;
    // マージ用のサイドカーを先に集めておきます（順序は問いません）
    let mut pending: Vec<(&EntryIn, String, Vec<u8>)> = Vec::new();
    for e in &entries {
        if !raw {
            if let Some(target) = appledouble_target(&e.name) {
                pending.push((e, target, entry_data(&zip, e)?));
                continue;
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
        } else {
            if let Some(parent) = out_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fs::write(&out_path, &data)
                .map_err(|err| format!("{}を書き出せません: {err}", out_path.display()))?;
            written += 1;
        }
    }
    if !raw {
        for (_, target, ad) in &pending {
            if let Ok(parts) = ad_parse(ad) {
                for p in &parts {
                    if p.id == AD_RESOURCE && !p.data.is_empty() {
                        #[cfg(windows)]
                        {
                            let out_path = safe_join(&dest, target)?;
                            let ads = format!("{}:rsrc", out_path.display());
                            let _ = fs::write(&ads, &p.data);
                        }
                        #[cfg(not(windows))]
                        {
                            let _ = (target, &p.data);
                        }
                    }
                }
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
        if is_appledouble(&e.name) || (remove_ds_store && base == ".DS_Store") {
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
            mtime_unix: unix_from_dos(e.dos_time, e.dos_date),
        });
    }
    let opts = WriteOpts {
        store: has_flag(args, &["--store"]),
        deterministic: has_flag(args, &["--deterministic"]),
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
