//! Parse only the explicit .vrcast PE section of a trusted Windows image.
//! DLLs and helper programs are read from signed, bounded spans of that image.
//! Do not load a downloaded module to inspect or unpack it.
use super::release::{MAX_BYTES, digest, version};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub(super) const EXE: &str = "VRCast Bridge.exe";
pub(super) const MARKER: &str = ".payload";
const FAMILY: &str = "VRCGPUI1";
const HELPERS: [&str; 2] = ["tools/VRCast.AudioCapture.exe", "tools/VRCast.WindowCapture.exe"];

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    family: String,
    pub version: String,
    pub sha256: String,
    pub size: u64,
}

impl Identity {
    /// The caller already verified and locked this launcher. Compare the
    /// complete file, including the Authenticode signature, on that handle.
    pub fn matches_launcher(&self, file:&mut File) -> Result<bool> {
        if file.metadata()?.len()!=self.size {return Ok(false);}
        file.rewind()?;
        Ok(file_hash(file,self.size)?==self.sha256)
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let marker: Self = serde_json::from_slice(&small(&path.join(MARKER))?)?;
        ensure!(marker.family == FAMILY && version(&marker.version).is_some() && digest(&marker.sha256)
            && (1..=MAX_BYTES).contains(&marker.size), "Неверная метка установленной версии.");
        Ok(marker)
    }
}

struct Part {
    name: String,
    offset: u64,
    length: u64,
}

pub(super) struct Image {
    file: File,
    pub id: Identity,
    parts: Vec<Part>,
}

pub(super) struct Verified {
    pub executable: PathBuf,
    pub id: Identity,
    // Win32 deny-write/deny-delete handles live until CreateProcess returns.
    _files: Vec<File>,
}

fn ordinary(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() { return false; }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE: u32 = 0x400;
        if meta.file_attributes() & REPARSE != 0 { return false; }
    }
    true
}

pub(super) fn check_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_dir() && ordinary(&meta), "Ожидается обычная папка обновления.");
    Ok(())
}

pub(super) fn ensure_dir(path: &Path) -> Result<()> {
    if let Err(e) = fs::create_dir(path) && e.kind() != std::io::ErrorKind::AlreadyExists {
        return Err(e.into());
    }
    check_dir(path)
}

pub(super) fn open_file(path: &Path) -> Result<File> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_file() && ordinary(&meta), "Ожидается обычный файл обновления.");
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        options.share_mode(FILE_SHARE_READ).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && ordinary(&meta), "Не удалось закрепить файл обновления.");
    Ok(file)
}

pub(super) fn small(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    open_file(path)?.take(1025).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1024, "Метка обновления слишком велика.");
    Ok(bytes)
}

pub(super) fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("Нет папки приложения.")?)?;
    temp.write_all(bytes)?;
    temp.as_file_mut().sync_all()?;
    replace(temp.into_temp_path(), path)
}

/// A bootstrap reader or Windows file indexer can hold the destination for
/// a few milliseconds. Retry only the atomic rename, preserving the old file
/// and the exact already-flushed temporary bytes (as in launcher/Layout.cs).
pub(super) fn replace(mut temp: tempfile::TempPath, path: &Path) -> Result<()> {
    let mut retries = 0u32;
    loop {
        match temp.persist(path) {
            Ok(()) => return Ok(()),
            Err(error) if cfg!(windows) && retries < 5
                && matches!(error.error.raw_os_error(), Some(5 | 32 | 33)) => {
                temp = error.path;
                std::thread::sleep(std::time::Duration::from_millis(40u64 << retries));
                retries += 1;
            }
            Err(error) => return Err(error.error.into()),
        }
    }
}

fn file_hash(reader: &mut impl Read, length: u64) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        let n = remaining.min(buffer.len() as u64) as usize;
        reader.read_exact(&mut buffer[..n])?;
        hash.update(&buffer[..n]);
        remaining -= n as u64;
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn optional_file(path: &Path) -> Result<Option<File>> {
    match open_file(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

fn optional_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(meta.is_dir() && ordinary(&meta), "Ожидается обычная папка обновления.");
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn file_matches(path: &Path, length: u64, sha256: &str) -> Result<bool> {
    let Some(mut file) = optional_file(path)? else { return Ok(false); };
    Ok(file.metadata()?.len() == length && file_hash(&mut file, length)? == sha256)
}

fn pending_selection(root: &Path, number: &str) -> Result<Vec<File>> {
    let mut guards = Vec::new();
    for name in ["current.txt", "previous.txt"] {
        let Some(mut file) = optional_file(&root.join(name))? else { continue; };
        let mut text = String::new();
        (&mut file).take(1025).read_to_string(&mut text)?;
        let selected = text.trim_start_matches('\u{feff}').trim();
        let parsed = semver::Version::parse(selected).context("Неизвестная метка установленной версии.")?;
        ensure!(text.len() <= 1024 && parsed.pre.is_empty() && parsed.build.is_empty()
            && parsed.to_string() == selected, "Неизвестная метка установленной версии.");
        ensure!(selected != number, "Нельзя заменять файлы текущей или предыдущей версии.");
        // Deny-delete handles also keep these pointers stable on Windows.
        guards.push(file);
    }
    Ok(guards)
}

#[cfg(windows)]
fn unused_executable(path: &Path) -> Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    if optional_file(path)?.is_none() { return Ok(None); }
    // Write access fails for a mapped Windows executable. Denying all sharing
    // also keeps another launcher from verifying or starting it during repair.
    let file = OpenOptions::new().read(true).write(true).share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)
        .context("Программа используется. Закройте её перед восстановлением файлов обновления.")?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && ordinary(&meta), "Ожидается обычный файл программы.");
    Ok(Some(file))
}

fn fixed<const N: usize>(reader: &mut impl Read) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn field(reader: &mut impl Read) -> Result<String> {
    let n = u16::from_le_bytes(fixed(reader)?) as usize;
    ensure!((1..=96).contains(&n), "Некорректная длина поля обновления.");
    let mut bytes = vec![0u8; n];
    reader.read_exact(&mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}

fn name_ok(name: &str) -> bool {
    if HELPERS.contains(&name) || name == "tools/plink.exe" { return true; }
    let Some(stem) = name.strip_suffix(".dll") else { return false };
    if stem.is_empty() || stem.starts_with('.') || stem.ends_with('.') || stem.contains("..")
        || !stem.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')) {
        return false;
    }
    let first = stem.split('.').next().unwrap_or_default().to_ascii_uppercase();
    !matches!(first.as_str(), "AUX" | "NUL" | "CON" | "PRN" | "CLOCK$")
        && !["COM", "LPT"].iter().any(|prefix| first.strip_prefix(*prefix)
            .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit()))
}

fn locate(file: &mut File, size: u64) -> Result<(u64, u64)> {
    file.rewind()?;
    ensure!(fixed::<2>(file)? == *b"MZ", "Это не установщик Windows.");
    file.seek(SeekFrom::Start(0x3c))?;
    let pe = u32::from_le_bytes(fixed(file)?) as u64;
    ensure!((64..size).contains(&pe), "Некорректный заголовок PE.");
    file.seek(SeekFrom::Start(pe))?;
    let header = fixed::<24>(file)?;
    let word = |at: usize| u16::from_le_bytes([header[at], header[at+1]]);
    ensure!(&header[..4] == b"PE\0\0" && word(4) == 0x8664 && word(22) & 0x2000 == 0,
        "Ожидается программа Windows x64.");
    let count = word(6) as u64;
    let optional = word(20) as u64;
    ensure!((1..=96).contains(&count) && optional >= 112
        && u16::from_le_bytes(fixed(file)?) == 0x020b, "Некорректный формат программы.");
    let table = pe + 24 + optional;
    let end = table + 40 * count;
    ensure!(end <= size, "Повреждена таблица секций.");
    file.seek(SeekFrom::Start(table))?;
    let mut found = None;
    for _ in 0..count {
        let row = fixed::<40>(file)?;
        if &row[..8] != b".vrcast\0" { continue; }
        let dword = |at: usize| u32::from_le_bytes(row[at..at+4].try_into().unwrap()) as u64;
        let (used, raw, start) = (dword(8), dword(16), dword(20));
        ensure!(found.is_none() && used >= 12 && used <= raw && start >= end
            && start + raw <= size, "Повреждена секция обновления.");
        found = Some((start, used));
    }
    found.context("В файле нет нативной версии VRCast Bridge.")
}

fn contents(file: &mut File, offset: u64, size: u64) -> Result<(String, Vec<Part>)> {
    let end = offset.checked_add(size).context("Недопустимый размер секции.")?;
    file.seek(SeekFrom::Start(offset))?;
    ensure!(&fixed::<8>(file)? == FAMILY.as_bytes(), "Неверный формат нативной сборки.");
    let text = field(file)?;
    ensure!(version(&text).is_some(), "Установщик содержит неподдерживаемую версию.");
    let count = u16::from_le_bytes(fixed(file)?);
    ensure!((2..=32).contains(&count), "Неверное количество компонентов обновления.");
    let mut parts = vec![];
    let mut names = HashSet::new();
    for _ in 0..count {
        let name = field(file)?;
        ensure!(name_ok(&name) && names.insert(name.to_ascii_lowercase()),
            "Неизвестный или повторяющийся компонент.");
        let length = u64::from_le_bytes(fixed(file)?);
        let offset = file.stream_position()?;
        ensure!(length > 0 && length <= end.saturating_sub(offset), "Неполный компонент обновления.");
        file.seek(SeekFrom::Start(offset + length))?;
        parts.push(Part { name, offset, length });
    }
    ensure!(HELPERS.iter().all(|name| parts.iter().any(|part| part.name == *name)),
        "Отсутствуют компоненты захвата звука или окна.");
    ensure!(file.stream_position()? == end, "Лишние данные в секции обновления.");
    Ok((text, parts))
}

impl Image {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = open_file(path)?;
        let size = file.metadata()?.len();
        ensure!((1..=MAX_BYTES).contains(&size), "Недопустимый размер файла обновления.");
        super::trust::verify(path, &file)?;
        let (id, parts) = Self::inspect(&mut file, size)?;
        Ok(Self { file, id, parts })
    }

    fn inspect(file: &mut File, size: u64) -> Result<(Identity, Vec<Part>)> {
        let (offset, length) = locate(file, size)?;
        let (version, parts) = contents(file, offset, length)?;
        file.rewind()?;
        let sha256 = file_hash(file, size)?;
        Ok((Identity { family:FAMILY.into(), version, sha256, size }, parts))
    }

    pub fn check(&self, version: &str, digest: &str, size: u64) -> Result<()> {
        ensure!(self.id.version == version && self.id.sha256 == digest && self.id.size == size,
            "Подписанный файл отличается от объявленного выпуска.");
        Ok(())
    }

    fn extract(&mut self, dir: &Path) -> Result<()> {
        let mut output = File::create_new(dir.join(EXE))?;
        self.file.rewind()?;
        ensure!(std::io::copy(&mut self.file, &mut output)? == self.id.size,
            "Установщик скопирован не полностью.");
        output.sync_all()?;
        drop(output);
        fs::create_dir(dir.join("tools"))?;
        for part in &self.parts {
            self.file.seek(SeekFrom::Start(part.offset))?;
            let mut output = File::create_new(dir.join(&part.name))?;
            ensure!(std::io::copy(&mut (&mut self.file).take(part.length), &mut output)? == part.length,
                "Компонент скопирован не полностью.");
            output.sync_all()?;
        }
        write(&dir.join(MARKER), &serde_json::to_vec(&self.id)?)
    }

    fn repair_inventory(&self, dir: &Path) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let path = entry.path();
            if name == "tools" {
                check_dir(&path)?;
                for tool in fs::read_dir(path)? {
                    let tool = tool?;
                    let name = tool.file_name();
                    ensure!(self.parts.iter().any(|part| part.name.strip_prefix("tools/")
                        .is_some_and(|expected| name == expected)),
                        "В папке компонентов есть посторонние файлы.");
                    open_file(&tool.path())?;
                }
            } else {
                ensure!(name == EXE || name == MARKER || self.parts.iter().any(|part| name == part.name.as_str()),
                    "В папке этой версии есть посторонние файлы.");
                open_file(&path)?;
            }
        }
        Ok(())
    }

    fn replace_part(&mut self, path: &Path, offset: u64, length: u64) -> Result<()> {
        let dir = path.parent().context("Нет папки компонента обновления.")?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        self.file.seek(SeekFrom::Start(offset))?;
        ensure!(io::copy(&mut (&mut self.file).take(length), &mut temp)? == length,
            "Компонент скопирован не полностью.");
        temp.as_file_mut().sync_all()?;
        let path_exists = optional_file(path)?.is_some();
        let temp = temp.into_temp_path();
        if path_exists {
            replace(temp, path)?;
        } else {
            temp.persist_noclobber(path).map_err(|error| error.error)?;
        }
        Ok(())
    }

    fn repair_pending(&mut self, root: &Path, dir: &Path) -> Result<()> {
        let tools = dir.join("tools");
        optional_directory(&tools)?;
        let exe = dir.join(EXE);
        let replace_exe = !file_matches(&exe, self.id.size, &self.id.sha256)?;
        let mut damaged = Vec::new();
        for part in &self.parts {
            let path = dir.join(&part.name);
            self.file.seek(SeekFrom::Start(part.offset))?;
            let expected = file_hash(&mut self.file, part.length)?;
            if !file_matches(&path, part.length, &expected)? {
                damaged.push((path, part.offset, part.length));
            }
        }
        if !replace_exe && damaged.is_empty() { return Ok(()); }

        // The marker was checked against the freshly verified image. Refuse
        // to repair selected versions, foreign files, or links. No directory
        // is removed, and an interrupted copy leaves the old bytes in place.
        let _selection = pending_selection(root, &self.id.version)?;
        let _marker = open_file(&dir.join(MARKER))?;
        ensure!(Identity::from_file(dir)? == self.id, "Метка ожидающей версии изменилась.");
        self.repair_inventory(dir)?;
        #[cfg(windows)]
        let running = unused_executable(&exe)?;
        ensure_dir(&tools)?;
        for (path, offset, length) in damaged {
            self.replace_part(&path, offset, length)?;
        }
        #[cfg(windows)]
        drop(running);
        if replace_exe { self.replace_part(&exe, 0, self.id.size)?; }
        Ok(())
    }

    pub fn stage(mut self, root: &Path) -> Result<Identity> {
        let app = root.join("app");
        check_dir(root)?;
        ensure_dir(&app)?;
        let target = app.join(&self.id.version);
        if optional_directory(&target)? {
            ensure!(Identity::from_file(&target)? == self.id,
                "Папка этой версии уже занята другим выпуском.");
            self.repair_pending(root, &target)?;
        } else {
            let temp = tempfile::Builder::new().prefix(".native-").tempdir_in(&app)?;
            self.extract(temp.path())?;
            // No old version or unrecognized directory is ever removed.
            fs::rename(temp.path(), &target)?;
            let _ = temp.keep();
        }
        Ok(self.id)
    }

    pub fn verify_payload(mut self, dir: &Path, expected: &str) -> Result<Verified> {
        ensure!(self.id.version == expected && self.id == Identity::from_file(dir)?,
            "Метка версии не совпадает с программой.");
        check_dir(&dir.join("tools"))?;
        let mut files = vec![];
        for part in &self.parts {
            let mut component = open_file(&dir.join(&part.name))?;
            self.file.seek(SeekFrom::Start(part.offset))?;
            ensure!(component.metadata()?.len() == part.length
                && file_hash(&mut component, part.length)? == file_hash(&mut self.file, part.length)?,
                "Компонент установленной версии изменился.");
            files.push(component);
        }
        files.push(self.file);
        Ok(Verified { id:self.id, executable:dir.join(EXE), _files:files })
    }
}

pub(super) fn installed(root: &Path, number: &str) -> Result<Verified> {
    ensure!(version(number).is_some(), "Неизвестная версия программы.");
    let app = root.join("app");
    check_dir(&app)?;
    let dir = app.join(number);
    check_dir(&dir)?;
    Image::open(&dir.join(EXE))?.verify_payload(&dir, number)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn write_field(blob: &mut Vec<u8>, value: &str) {
        blob.extend_from_slice(&(value.len() as u16).to_le_bytes());
        blob.extend_from_slice(value.as_bytes());
    }

    pub(in crate::update) fn pack(number: &str, names: &[&str]) -> Vec<u8> {
        let mut blob = b"VRCGPUI1".to_vec();
        write_field(&mut blob, number);
        blob.extend_from_slice(&(names.len() as u16).to_le_bytes());
        for name in names {
            write_field(&mut blob, name);
            blob.extend_from_slice(&6u64.to_le_bytes());
            blob.extend_from_slice(b"sample");
        }
        let mut pe = vec![0u8; 512];
        pe[0..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&128u32.to_le_bytes());
        pe[128..132].copy_from_slice(b"PE\0\0");
        pe[132..134].copy_from_slice(&0x8664u16.to_le_bytes());
        pe[134..136].copy_from_slice(&1u16.to_le_bytes());
        pe[148..150].copy_from_slice(&240u16.to_le_bytes());
        pe[152..154].copy_from_slice(&0x020bu16.to_le_bytes());
        pe[392..400].copy_from_slice(b".vrcast\0");
        pe[400..404].copy_from_slice(&(blob.len() as u32).to_le_bytes());
        pe[408..412].copy_from_slice(&(blob.len() as u32).to_le_bytes());
        pe[412..416].copy_from_slice(&512u32.to_le_bytes());
        pe.extend_from_slice(&blob);
        pe
    }

    // Only tests of the section parser and extraction use unsigned synthetic
    // bytes. Neither production entry point nor these tests execute a fixture.
    pub(in crate::update) fn synthetic(data: &[u8]) -> Result<Image> {
        let mut file = tempfile::tempfile()?;
        file.write_all(data)?;
        let (id, parts) = Image::inspect(&mut file, data.len() as u64)?;
        Ok(Image { file, id, parts })
    }

    // The test image has an inert entry point and is never executed. The
    // caller pins both its whole-file digest and its single-use signer. Both
    // production trust entry points must explicitly reject the same file.
    #[cfg(windows)]
    pub(in crate::update) fn rejected_fixture(path: &Path, sha: &str, signer: &str) -> Result<Image> {
        ensure!(digest(sha) && digest(signer), "missing VM fixture identity");
        let mut file = open_file(path)?;
        super::super::trust::assert_refused_fixture(path, &file, signer);
        ensure!(Image::open(path).is_err(), "fixture accepted by production Image::open");
        let len = file.metadata()?.len();
        let (id, parts) = Image::inspect(&mut file, len)?;
        ensure!(id.sha256 == sha && id.version == "0.63.0", "unexpected VM test fixture");
        Ok(Image { file, id, parts })
    }

    #[cfg(windows)]
    #[test]
    fn compiler_keeps_the_exact_versioned_resource_in_the_native_pe() -> Result<()> {
        let expected = std::hint::black_box(&crate::update::NATIVE_BUNDLE);
        let own = std::env::current_exe()?;
        let debug = own.parent().and_then(Path::parent).unwrap().join("vrcast-bridge.exe");
        let mut images = vec![own];
        if debug.is_file() && std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") {
            images.push(debug);
        }
        for path in images {
            let mut file = File::open(&path)?;
            let length = file.metadata()?.len();
            let (start, used) = locate(&mut file, length)?;
            assert_eq!(used as usize, expected.len());
            file.seek(SeekFrom::Start(start))?;
            assert_eq!(file_hash(&mut file, used)?, format!("{:x}", Sha256::digest(expected)));
            file.seek(SeekFrom::Start(start))?;
            assert_eq!(&fixed::<8>(&mut file)?, FAMILY.as_bytes());
            assert_eq!(field(&mut file)?, env!("CARGO_PKG_VERSION"));
            println!("NATIVE-BUNDLE file={} bytes={used}", path.file_name().unwrap().to_string_lossy());
        }
        Ok(())
    }

    #[test]
    fn supported_bundles_are_extracted_atomically_and_bound_to_the_exe() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let data = pack("0.64.1", &[HELPERS[0], HELPERS[1], "tools/plink.exe", "graphics.dll"]);
        let previous = root.join("app/0.62.6");
        fs::create_dir_all(&previous)?;
        fs::write(previous.join(MARKER), "legacy")?;
        fs::write(root.join("current.txt"), "0.62.6")?;
        let id = synthetic(&data)?.stage(root)?;
        let target = root.join("app/0.64.1");
        assert_eq!(Identity::from_file(&target)?, id);
        assert!(synthetic(&data)?.verify_payload(&target, "0.64.1").is_ok());
        assert_eq!(synthetic(&data)?.stage(root)?, id);
        assert!(installed(root,"0.64.1").is_err(), "unsigned image passed the real entry point");
        assert!(installed(root,"0.62.6").is_err());
        assert_eq!(fs::read(target.join(EXE))?, data);
        assert_eq!(fs::read(target.join(HELPERS[1]))?, b"sample");
        fs::write(target.join(HELPERS[1]), b"change")?;
        assert!(synthetic(&data)?.verify_payload(&target,"0.64.1").is_err());
        assert_eq!(fs::read(previous.join(MARKER))?, b"legacy");
        assert_eq!(fs::read(root.join("current.txt"))?, b"0.62.6");
        Ok(())
    }

    #[test]
    fn ambiguous_sections_missing_helpers_or_non_native_content_are_refused() {
        let data = pack("0.64.1", &HELPERS);
        for at in [0, 60, 128, 132, 152, 392, 400, 412, 512] {
            let mut invalid = data.clone();
            invalid[at] ^= 0x7f;
            assert!(synthetic(&invalid).is_err(), "accepted invalid PE at {at}");
        }
        assert!(synthetic(&data[..data.len()-1]).is_err());
        assert!(synthetic(&pack("0.62.6", &HELPERS)).is_err());
        assert!(synthetic(&pack("0.64.1", &[HELPERS[0], "graphics.dll"])).is_err());
        assert!(synthetic(&pack("0.64.1", &[HELPERS[0], HELPERS[1],"light.dll","LIGHT.dll"])).is_err());
        for bad in ["../bad.dll", "tools/../b.dll", "a.\\b.dll", ":bad.dll", "COM1.dll",
            "NUL.dll", "/absolute.dll", "other.exe", "tools/new.exe", ""] {
            assert!(synthetic(&pack("0.64.1", &[HELPERS[0], HELPERS[1], bad])).is_err());
        }
    }

    #[test]
    fn never_replace_an_unrecognized_existing_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let existing = dir.path().join("app/0.64.1");
        fs::create_dir_all(&existing)?;
        fs::write(existing.join("notes.txt"), "keep")?;
        assert!(synthetic(&pack("0.64.1", &HELPERS))?.stage(dir.path()).is_err());
        assert_eq!(fs::read(existing.join("notes.txt"))?, b"keep");
        assert!(!existing.join(EXE).exists());
        Ok(())
    }

    #[test]
    fn retry_repair_restores_missing_and_damaged_files_from_the_same_image() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let data = pack("0.64.1", &[HELPERS[0], HELPERS[1], "graphics.dll"]);
        let id = synthetic(&data)?.stage(root)?;
        let pending = root.join("app/0.64.1");
        fs::write(root.join("current.txt"), b"0.64.0")?;
        fs::write(root.join("previous.txt"), b"0.63.0")?;
        let marker = fs::read(pending.join(MARKER))?;
        fs::remove_file(pending.join(EXE))?;
        fs::write(pending.join(HELPERS[0]), b"broken")?;
        fs::remove_file(pending.join("graphics.dll"))?;
        assert!(synthetic(&data)?.verify_payload(&pending, "0.64.1").is_err());

        assert_eq!(synthetic(&data)?.stage(root)?, id);
        let verified = synthetic(&data)?.verify_payload(&pending, "0.64.1")?;
        assert_eq!(verified.id, id);
        assert_eq!(fs::read(pending.join(EXE))?, data);
        assert_eq!(fs::read(pending.join(MARKER))?, marker);
        assert_eq!(small(&root.join("current.txt"))?, b"0.64.0");
        assert_eq!(small(&root.join("previous.txt"))?, b"0.63.0");
        Ok(())
    }

    #[test]
    fn repair_skips_selected_versions_foreign_files_and_different_identity() -> Result<()> {
        let data = pack("0.64.1", &HELPERS);
        for pointer in ["current.txt", "previous.txt", ""] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            synthetic(&data)?.stage(root)?;
            let target = root.join("app/0.64.1");
            let damaged = target.join(HELPERS[1]);
            fs::write(&damaged, b"broken")?;
            if !pointer.is_empty() {
                fs::write(root.join(pointer), "\u{feff}0.64.1\r\n")?;
                assert!(synthetic(&data)?.stage(root).is_err());
            } else {
                for sentinel in [target.join("notes.txt"), target.join("tools/notes.txt")] {
                    fs::write(&sentinel, b"keep")?;
                    assert!(synthetic(&data)?.stage(root).is_err());
                    assert_eq!(fs::read(&sentinel)?, b"keep");
                    fs::remove_file(sentinel)?;
                }
                let other = pack("0.64.1", &[HELPERS[0], HELPERS[1], "other.dll"]);
                assert!(synthetic(&other)?.stage(root).is_err());
                assert!(!target.join("other.dll").exists());
            }
            assert_eq!(fs::read(damaged)?, b"broken");
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn pending_repair_keeps_a_pinned_executable_and_its_helpers_unchanged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let data = pack("0.64.1", &HELPERS);
        synthetic(&data)?.stage(root)?;
        let target = root.join("app/0.64.1");
        let helper = target.join(HELPERS[0]);
        fs::write(&helper, b"broken")?;
        let pinned = open_file(&target.join(EXE))?;
        assert!(synthetic(&data)?.stage(root).is_err());
        assert_eq!(fs::read(&helper)?, b"broken");
        drop(pinned);
        synthetic(&data)?.stage(root)?;
        assert_eq!(fs::read(helper)?, b"sample");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn pending_pointer_read_can_finish_while_committing_without_loosening_program_locks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let current = dir.path().join("current.txt");
        write(&current, b"0.63.5")?;
        let mut reader = open_file(&current)?;
        let pending = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(90));
            let mut snapshot = String::new();
            reader.read_to_string(&mut snapshot).unwrap();
            snapshot
        });
        write(&current, b"0.64.0")?;
        assert_eq!(pending.join().unwrap(), "0.63.5");
        assert_eq!(small(&current)?, b"0.64.0");
        let image = dir.path().join(EXE);
        fs::write(&image, b"synthetic")?;
        let pinned = open_file(&image)?;
        assert!(fs::remove_file(&image).is_err());
        assert!(File::create(&image).is_err());
        drop(pinned);
        assert_eq!(fs::read(&image)?, b"synthetic");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn skip_directory_links_and_file_links() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        symlink(other.path(), dir.path().join("app"))?;
        assert!(synthetic(&pack("0.64.1", &HELPERS))?.stage(dir.path()).is_err());
        let ordinary = other.path().join("item");
        fs::write(&ordinary, "keep")?;
        let link = dir.path().join("item");
        symlink(&ordinary, &link)?;
        assert!(open_file(&link).is_err());
        assert_eq!(fs::read(ordinary)?, b"keep");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn repair_will_not_follow_or_replace_component_links() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let data = pack("0.64.1", &HELPERS);
        synthetic(&data)?.stage(root)?;
        let target = root.join("app/0.64.1");
        let outside = root.join("user-file");
        fs::write(&outside, b"keep")?;
        let component = target.join(HELPERS[0]);
        fs::remove_file(&component)?;
        symlink(&outside, &component)?;
        assert!(synthetic(&data)?.stage(root).is_err());
        assert_eq!(fs::read_link(component)?, outside);
        assert_eq!(fs::read(outside)?, b"keep");
        Ok(())
    }
}
