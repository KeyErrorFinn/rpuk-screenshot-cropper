//! Values the Electron version saved were produced by Node. Image IDs, folder identities, cache keys and paths have to
//! come out exactly the same here, or saved favourites, tags and upload history no longer match their files.

use chrono::{DateTime, Local, SecondsFormat, TimeZone, Utc};
use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
};

/// 100 ns intervals between 1601 (Windows) and 1970 (Unix).
const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: i64 = 10_000_000;

/// The parts of Node's `fs.Stats` that the app uses.
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ms: f64,
    pub birthtime_ms: f64,
    pub is_directory: bool,
}

/// `fs.Stats` time in milliseconds. Node reads the seconds as an unsigned 32-bit number, so dates before 1970 wrap.
fn node_milliseconds(filetime: u64) -> f64 {
    let ticks = filetime as i64 - UNIX_EPOCH_TICKS;
    let seconds = ticks.div_euclid(TICKS_PER_SECOND) as u32;
    let nanoseconds = ticks.rem_euclid(TICKS_PER_SECOND) * 100;
    f64::from(seconds) * 1000.0 + nanoseconds as f64 / 1_000_000.0
}

pub fn stat(path: &Path) -> io::Result<Stats> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle belongs to `file`, which stays open for the call.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(io::Error::other)?;
    let join = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    Ok(Stats {
        dev: u64::from(info.dwVolumeSerialNumber),
        ino: join(info.nFileIndexHigh, info.nFileIndexLow),
        size: join(info.nFileSizeHigh, info.nFileSizeLow),
        mtime_ms: node_milliseconds(join(
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
        )),
        birthtime_ms: node_milliseconds(join(
            info.ftCreationTime.dwHighDateTime,
            info.ftCreationTime.dwLowDateTime,
        )),
        is_directory: info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0,
    })
}

/// JavaScript's `String(number)`, for the sizes that occur in file details (below 1e21).
pub fn js_number(value: f64) -> String {
    let text = value.to_string();
    let Some((_, decimals)) = text.split_once('.') else {
        return text;
    };
    // Some numbers lie exactly between two shortest decimals. Rust then takes the upper one and JavaScript the even
    // one, which is also what rounding to a fixed number of decimals gives.
    let even = format!("{value:.*}", decimals.len());
    if even.parse() == Ok(value) {
        even
    } else {
        text
    }
}

/// A number as JavaScript would write it to JSON: whole numbers without `.0`.
pub fn json_number(value: f64) -> serde_json::Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        serde_json::Value::from(value as i64)
    } else {
        serde_json::Value::from(value)
    }
}

/// `stats.dev` / `stats.ino` as text. Node holds them in a double, which rounds large file indexes.
pub fn js_file_number(value: u64) -> String {
    js_number(value as f64)
}

/// `${stats.dev}:${stats.ino}` with `{ bigint: true }`: exact, but signed 64-bit.
pub fn bigint_identity(stats: &Stats) -> String {
    format!("{}:{}", stats.dev as i64, stats.ino as i64)
}

/// The whole milliseconds of `stats.mtime`.
pub fn date_milliseconds(ms: f64) -> i64 {
    (ms + 0.5).floor() as i64
}

pub fn local_date(ms: f64) -> DateTime<Local> {
    Local
        .timestamp_millis_opt(date_milliseconds(ms))
        .single()
        .unwrap_or_default()
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// `new Date().toISOString()`
pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn root_and_rest(path: &str) -> (String, &str) {
    let bytes = path.as_bytes();
    if let Some(rest) = path.strip_prefix(r"\\") {
        let mut parts = rest.splitn(3, '\\');
        if let (Some(server), Some(share)) = (parts.next(), parts.next()) {
            if !server.is_empty() && !share.is_empty() {
                return (format!(r"\\{server}\{share}\"), parts.next().unwrap_or(""));
            }
        }
        return (String::new(), path);
    }
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        return (path[..3].to_string(), &path[3..]);
    }
    (String::new(), path)
}

/// `path.resolve(value)` for one path. Unlike the Windows API it keeps trailing dots and spaces, as Node does.
pub fn resolve(value: &str) -> String {
    let normalized = value.replace('/', r"\");
    let (mut root, mut rest) = root_and_rest(&normalized);
    let absolute;
    if root.is_empty() {
        absolute = std::path::absolute(if normalized.is_empty() {
            "."
        } else {
            &normalized
        })
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| normalized.clone());
        (root, rest) = root_and_rest(&absolute);
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split('\\') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    format!("{root}{}", segments.join(r"\"))
}

/// `path.join(directory, name)` for a resolved directory and a relative path without `..`.
pub fn join(directory: &str, name: &str) -> String {
    let name = name.replace('/', r"\");
    format!(r"{}\{name}", directory.trim_end_matches('\\'))
}

pub fn dirname(path: &str) -> String {
    let (root, rest) = root_and_rest(path);
    match rest.rfind('\\') {
        Some(index) => format!("{root}{}", &rest[..index]),
        None => root,
    }
}

pub fn basename(path: &str) -> &str {
    path.trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
}

/// `path.extname`: a leading dot does not start an extension.
pub fn extname(path: &str) -> &str {
    let name = basename(path);
    match name.rfind('.') {
        Some(0) | None => "",
        Some(index) => &name[index..],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Times read by the Electron 37 main process for files with these exact Windows times.
    #[test]
    fn times_match_the_values_electron_saved() {
        let filetime = |unix_ns: i128| (unix_ns / 100) as i64 + UNIX_EPOCH_TICKS;
        for (nanoseconds, expected) in [
            (1_798_069_773_598_444_600_i128, "1798069773598.4446"),
            (1_798_069_773_599_492_200, "1798069773599.4922"),
            (1_664_403_200_999_999_900, "1664403201000"),
            (1_664_403_200_123_456_700, "1664403200123.4568"),
            (1_675_514_311_111_111_100, "1675514311111.111"),
            (1_798_069_757_427_000_000, "1798069757427"),
            // 1965 and 1969: Node wraps the seconds instead of returning a negative number.
            (-152_391_232_876_543_300, "4142576063123.4565"),
            (-500_000, "4294967295999.5"),
        ] {
            assert_eq!(
                js_number(node_milliseconds(filetime(nanoseconds) as u64)),
                expected
            );
        }
    }

    #[test]
    fn large_file_indexes_are_rounded_like_a_javascript_number() {
        for (value, expected) in [
            (562_949_955_995_325_u64, "562949955995325"),
            (9_007_199_254_740_993, "9007199254740992"),
            (12_345_678_901_234_567_890, "12345678901234567000"),
            (18_446_744_073_709_551_615, "18446744073709552000"),
        ] {
            assert_eq!(js_file_number(value), expected);
        }
    }

    /// File times have steps of 100 ns, and some of them lie exactly between two shortest decimals.
    #[test]
    fn numbers_are_written_like_node_writes_them() {
        let numbers = "const t=i=>1.7e12+i*7654321+(i*8191%10000000)/1e4;const n=[];for(let i=0;i<40000;i++)n.push(t(i),1.7e12+i+(2*i+1)%4096/4096);";
        let script = format!("{numbers}const v=new DataView(new ArrayBuffer(8));console.log(n.map(x=>{{v.setFloat64(0,x);return v.getBigUint64(0)+' '+x}}).join(String.fromCharCode(10)))");
        let output = Command::new("node")
            .args(["-e", &script])
            .output()
            .expect("Node is needed for this comparison");
        let output = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.lines().count(), 80_000);
        for line in output.lines() {
            let (bits, expected) = line.split_once(' ').unwrap();
            assert_eq!(js_number(f64::from_bits(bits.parse().unwrap())), expected);
        }
        assert_eq!(js_number(1_798_073_004_640.406_3), "1798073004640.4062");
    }

    /// Compares every value with the Node on this computer, for files with awkward times and for a folder.
    #[test]
    fn file_details_match_node() {
        let directory = tempfile::tempdir().unwrap();
        for index in 0..12_u64 {
            let path = directory.path().join(format!("shot {index} é.png"));
            std::fs::write(&path, vec![0; index as usize * 7]).unwrap();
            let time = std::time::UNIX_EPOCH
                + std::time::Duration::from_nanos(
                    1_600_000_000_000_000_000 + index * 7_777_777_123_456_700,
                );
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
        }
        std::fs::create_dir(directory.path().join("folder")).unwrap();
        let script = "const fs=require('fs'),p=require('path'),d=process.argv[1];for(const n of fs.readdirSync(d)){const f=p.join(d,n),s=fs.statSync(f),b=fs.statSync(f,{bigint:true});console.log([n,s.dev,s.ino,s.birthtimeMs,s.mtimeMs,s.isDirectory()?0:s.size,s.mtime.getTime(),`${b.dev}:${b.ino}`].join('|'))}";
        let output = Command::new("node")
            .args(["-e", script])
            .arg(directory.path())
            .output()
            .expect("Node is needed for this comparison");
        let output = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.lines().count(), 13);
        for line in output.lines() {
            let name = line.split('|').next().unwrap();
            let stats = stat(&directory.path().join(name)).unwrap();
            let actual = [
                name.to_string(),
                js_file_number(stats.dev),
                js_file_number(stats.ino),
                js_number(stats.birthtime_ms),
                js_number(stats.mtime_ms),
                if stats.is_directory { 0 } else { stats.size }.to_string(),
                date_milliseconds(stats.mtime_ms).to_string(),
                bigint_identity(&stats),
            ]
            .join("|");
            assert_eq!(actual, line);
        }
    }

    #[test]
    fn paths_resolve_like_node() {
        let cases = [
            r"C:\Shots",
            r"C:/Shots/",
            r"c:\a\.\b\..\c\\d",
            r"C:\",
            r"C:\..\x",
            r"\\server\share\a\..\b",
            r"\\server\share",
            r"C:\trailing. ",
            r"C:\a/b.c/..",
        ];
        let script =
            "for(const v of process.argv.slice(1))console.log(require('path').win32.resolve(v)+'|')";
        let output = Command::new("node")
            .args(["-e", script])
            .args(cases)
            .output()
            .expect("Node is needed for this comparison");
        let output = String::from_utf8(output.stdout).unwrap();
        for (case, line) in cases.iter().zip(output.lines()) {
            assert_eq!(format!("{}|", resolve(case)), line, "{case}");
        }
    }

    #[test]
    fn names_split_like_node() {
        assert_eq!(extname(r"C:\a.b\shot.final.PNG"), ".PNG");
        assert_eq!(extname(".png"), "");
        assert_eq!(extname("shot"), "");
        assert_eq!(basename(r"C:\a\shot.png"), "shot.png");
        assert_eq!(dirname(r"C:\a\shot.png"), r"C:\a");
        assert_eq!(dirname(r"C:\a"), r"C:\");
        assert_eq!(join(r"C:\", "a"), r"C:\a");
    }
}
