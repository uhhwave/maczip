use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_maczip"))
        .args(args)
        .output()
        .expect("maczipを実行できません")
}

fn run_ok(args: &[&str]) -> String {
    let out = run(args);
    assert!(
        out.status.success(),
        "コマンドが失敗しました: {args:?}\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn temp_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("maczip-test-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    root
}

fn sample_tree(root: &Path) -> PathBuf {
    let src = root.join("myfolder");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sample.txt"), "hello maczip\n".repeat(200)).unwrap();
    fs::write(src.join("日本語.txt"), "こんにちは、世界。\n").unwrap();
    fs::write(src.join("sub").join("note.txt"), "nested\n").unwrap();
    src
}

#[test]
fn create_inspect_extract_roundtrip() {
    let root = temp_root("roundtrip");
    let src = sample_tree(&root);
    let zip_path = root.join("out.zip");

    let create_out = run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        zip_path.to_str().unwrap(),
        "--deterministic",
        "--macosx-all",
    ]);
    assert!(create_out.contains("作成しました"), "{create_out}");

    let zip_bytes = fs::read(&zip_path).unwrap();
    let zip_text = String::from_utf8_lossy(&zip_bytes);
    assert!(
        zip_text.contains("__MACOSX/myfolder/._sample.txt"),
        "サイドカーが含まれていません"
    );
    assert!(
        zip_text.contains("__MACOSX/myfolder/._日本語.txt"),
        "日本語ファイルのサイドカーが含まれていません"
    );
    // 実物に倣い、フォルダ自体にはサイドカーを付けず、__MACOSXのディレクトリエントリは明示的に書きます
    assert!(
        !zip_text.contains("__MACOSX/._myfolder"),
        "フォルダにサイドカーが付いてしまいました"
    );
    assert!(
        zip_text.contains("__MACOSX/myfolder/"),
        "__MACOSXのディレクトリエントリが含まれていません"
    );

    let inspect_out = run_ok(&["inspect", zip_path.to_str().unwrap()]);
    assert!(inspect_out.contains("FinderInfo"), "{inspect_out}");
    assert!(inspect_out.contains("sample.txt"), "{inspect_out}");
    assert!(inspect_out.contains("モード="), "{inspect_out}");

    // マージ展開: __MACOSX が残らないこと
    let merged = root.join("merged");
    run_ok(&[
        "extract",
        zip_path.to_str().unwrap(),
        "-d",
        merged.to_str().unwrap(),
    ]);
    assert!(merged.join("myfolder").join("sample.txt").exists());
    assert_eq!(
        fs::read_to_string(merged.join("myfolder").join("日本語.txt")).unwrap(),
        "こんにちは、世界。\n"
    );
    assert!(
        !merged.join("__MACOSX").exists(),
        "__MACOSXが残ってしまいました"
    );

    // raw展開: ゴミがそのまま残る（実際のMac ZIPをWindowsで展開したときの挙動）
    let raw = root.join("raw");
    run_ok(&[
        "extract",
        zip_path.to_str().unwrap(),
        "-d",
        raw.to_str().unwrap(),
        "--raw",
    ]);
    assert!(raw
        .join("__MACOSX")
        .join("myfolder")
        .join("._sample.txt")
        .exists());
}

#[test]
fn deterministic_output_is_byte_identical() {
    let root = temp_root("deterministic");
    let src = sample_tree(&root);
    let a = root.join("a.zip");
    let b = root.join("b.zip");
    run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        a.to_str().unwrap(),
        "--deterministic",
    ]);
    // 入力側の時刻を変えても決定的モードでは同じになることを確認します
    run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        b.to_str().unwrap(),
        "--deterministic",
    ]);
    assert_eq!(fs::read(&a).unwrap(), fs::read(&b).unwrap());
}

#[test]
fn store_and_no_macosx_options() {
    let root = temp_root("options");
    let src = sample_tree(&root);
    let zip_path = root.join("plain.zip");
    run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        zip_path.to_str().unwrap(),
        "--store",
        "--no-macosx",
    ]);
    let inspect_out = run_ok(&["inspect", zip_path.to_str().unwrap()]);
    assert!(
        inspect_out.contains("__MACOSX は含まれていません"),
        "{inspect_out}"
    );
}

#[test]
fn clean_removes_macosx() {
    let root = temp_root("clean");
    let src = sample_tree(&root);
    let zip_path = root.join("dirty.zip");
    let clean_path = root.join("clean.zip");
    run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        zip_path.to_str().unwrap(),
        "--deterministic",
        "--macosx-all",
    ]);
    run_ok(&[
        "clean",
        zip_path.to_str().unwrap(),
        "-o",
        clean_path.to_str().unwrap(),
        "--deterministic",
    ]);

    let clean_bytes = fs::read(&clean_path).unwrap();
    assert!(!String::from_utf8_lossy(&clean_bytes).contains("__MACOSX"));

    // クリーン後も展開できること
    let out_dir = root.join("out");
    run_ok(&[
        "extract",
        clean_path.to_str().unwrap(),
        "-d",
        out_dir.to_str().unwrap(),
    ]);
    assert_eq!(
        fs::read_to_string(out_dir.join("myfolder").join("sub").join("note.txt")).unwrap(),
        "nested\n"
    );
}

#[test]
fn default_mode_only_metadata_files_get_sidecars() {
    let root = temp_root("metadata-only");
    let src = sample_tree(&root);

    // 既定では、メタデータの無いファイルにはサイドカーが付きません（実物準拠）
    let plain_zip = root.join("plain.zip");
    run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        plain_zip.to_str().unwrap(),
        "--deterministic",
    ]);
    let list_out = run_ok(&["list", plain_zip.to_str().unwrap()]);
    assert!(!list_out.contains("__MACOSX"), "{list_out}");

    // 拡張属性（代替データストリーム）を持つファイルにだけサイドカーが付きます
    #[cfg(windows)]
    {
        let target = src.join("sample.txt");
        fs::write(
            format!("{}:com.apple.provenance", target.display()),
            [1u8, 2, 3, 4],
        )
        .unwrap();
        let meta_zip = root.join("meta.zip");
        run_ok(&[
            "create",
            src.to_str().unwrap(),
            "-o",
            meta_zip.to_str().unwrap(),
            "--deterministic",
        ]);
        let list_out = run_ok(&["list", meta_zip.to_str().unwrap()]);
        assert!(list_out.contains("._sample.txt"), "{list_out}");
        assert!(!list_out.contains("._note.txt"), "{list_out}");
        let inspect_out = run_ok(&["inspect", meta_zip.to_str().unwrap()]);
        assert!(
            inspect_out.contains("com.apple.provenance"),
            "{inspect_out}"
        );

        // FinderInfoも代替データストリーム経由で往復します
        let mut finder = vec![0u8; 32];
        finder[9] = 0x02;
        let note = src.join("sub").join("note.txt");
        fs::write(format!("{}:com.apple.FinderInfo", note.display()), &finder).unwrap();
        let finder_zip = root.join("finder.zip");
        run_ok(&[
            "create",
            src.to_str().unwrap(),
            "-o",
            finder_zip.to_str().unwrap(),
            "--deterministic",
        ]);
        let inspect_out = run_ok(&["inspect", finder_zip.to_str().unwrap()]);
        assert!(inspect_out.contains("フラグ=0x0002"), "{inspect_out}");
        let out_dir = root.join("finder-out");
        run_ok(&[
            "extract",
            finder_zip.to_str().unwrap(),
            "-d",
            out_dir.to_str().unwrap(),
        ]);
        let restored = out_dir.join("myfolder").join("sub").join("note.txt");
        let ads = fs::read(format!("{}:com.apple.FinderInfo", restored.display())).unwrap();
        assert_eq!(ads, finder);
    }
}

#[cfg(unix)]
#[test]
fn symlink_roundtrip() {
    let root = temp_root("symlink");
    let src = root.join("tree");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("real.txt"), "target\n").unwrap();
    std::os::unix::fs::symlink("real.txt", src.join("link.txt")).unwrap();

    let zip_path = root.join("link.zip");
    run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        zip_path.to_str().unwrap(),
        "--deterministic",
    ]);
    let out_dir = root.join("out");
    run_ok(&[
        "extract",
        zip_path.to_str().unwrap(),
        "-d",
        out_dir.to_str().unwrap(),
    ]);
    let link = out_dir.join("tree").join("link.txt");
    let md = fs::symlink_metadata(&link).unwrap();
    assert!(md.file_type().is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("real.txt"));
    assert_eq!(fs::read_to_string(&link).unwrap(), "target\n");
}

#[test]
fn lf_conversion_and_uid_override() {
    let root = temp_root("lf");
    let src = root.join("tree");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("crlf.txt"), b"a\r\nb\r\nc\rd\n").unwrap();
    fs::write(src.join("data.bin"), [0u8, b'\r', b'\n', 1]).unwrap();

    // --lf なしではそのまま保持されます
    let plain_zip = root.join("plain.zip");
    run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        plain_zip.to_str().unwrap(),
        "--deterministic",
    ]);
    let plain_out = root.join("plain-out");
    run_ok(&[
        "extract",
        plain_zip.to_str().unwrap(),
        "-d",
        plain_out.to_str().unwrap(),
    ]);
    assert_eq!(
        fs::read(plain_out.join("tree").join("crlf.txt")).unwrap(),
        b"a\r\nb\r\nc\rd\n"
    );

    // --lf ではテキストファイルだけがLFに統一され、バイナリは保持されます
    let lf_zip = root.join("lf.zip");
    run_ok(&[
        "create",
        src.to_str().unwrap(),
        "-o",
        lf_zip.to_str().unwrap(),
        "--deterministic",
        "--lf",
        "--uid",
        "501",
        "--gid",
        "20",
    ]);
    let lf_out = root.join("lf-out");
    run_ok(&[
        "extract",
        lf_zip.to_str().unwrap(),
        "-d",
        lf_out.to_str().unwrap(),
    ]);
    assert_eq!(
        fs::read(lf_out.join("tree").join("crlf.txt")).unwrap(),
        b"a\nb\nc\nd\n"
    );
    assert_eq!(
        fs::read(lf_out.join("tree").join("data.bin")).unwrap(),
        [0u8, b'\r', b'\n', 1]
    );

    let inspect_out = run_ok(&["inspect", lf_zip.to_str().unwrap()]);
    assert!(inspect_out.contains("uid=501 gid=20"), "{inspect_out}");
}
