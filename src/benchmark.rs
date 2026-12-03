use std::{
    fs::OpenOptions,
    io::{self, Read, Seek, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
const MIB: usize = 1024 * 1024;
const BUFFER_ALIGNMENT: usize = 64 * 1024;

#[derive(Debug)]
pub enum Update {
    Uploading,
    Uploaded(Duration),
    Downloading,
    Downloaded(Duration),
}

pub fn measure(
    directory: &Path,
    size_mib: u32,
    mut report: impl FnMut(Update),
) -> Result<(), String> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let filename = format!("smb-speed-test-{}-{nonce:x}.tmp", std::process::id());

    // 只创建新文件，关闭句柄时由系统删除。读写绕过 Windows 文件数据缓存。
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_NO_BUFFERING)
        .open(directory.join(filename))
        .map_err(|err| io_error("创建测速文件", err))?;

    // 无缓冲 I/O 要求缓冲区地址、文件偏移和传输长度按扇区对齐。
    let mut storage = vec![0; MIB + BUFFER_ALIGNMENT - 1];
    let offset = storage.as_ptr().align_offset(BUFFER_ALIGNMENT);
    let block = &mut storage[offset..offset + MIB];
    let mut seed = (nonce as u64 ^ u64::from(std::process::id())).max(1);

    report(Update::Uploading);
    let mut elapsed = Duration::ZERO;
    for _ in 0..size_mib {
        fill_block(block, &mut seed);
        let started = Instant::now();
        file.write_all(block).map_err(|err| io_error("上传", err))?;
        elapsed += started.elapsed();
    }
    let started = Instant::now();
    file.sync_all()
        .map_err(|err| io_error("提交上传数据", err))?;
    report(Update::Uploaded(elapsed + started.elapsed()));

    file.rewind().map_err(|err| io_error("定位测速文件", err))?;
    report(Update::Downloading);
    let started = Instant::now();
    for _ in 0..size_mib {
        file.read_exact(block)
            .map_err(|err| io_error("下载", err))?;
    }
    let elapsed = started.elapsed();
    drop(file);
    report(Update::Downloaded(elapsed));
    Ok(())
}

pub(crate) fn fill_block(block: &mut [u8], state: &mut u64) {
    // 生成不同的数据块，降低 SMB 压缩影响。生成时间单独排除。
    for bytes in block.as_chunks_mut::<8>().0 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *bytes = state.to_le_bytes();
    }
}

fn io_error(step: &str, err: io::Error) -> String {
    match err.kind() {
        io::ErrorKind::PermissionDenied => {
            format!("{step}失败，请检查 SMB 凭据及目标目录的读、写和删除权限（{err}）。")
        }
        io::ErrorKind::NotFound => {
            format!("{step}失败，请检查共享目录是否存在（{err}）。")
        }
        _ if matches!(err.raw_os_error(), Some(39 | 112)) => {
            format!("{step}失败，目标磁盘空间不足（{err}）。")
        }
        _ if matches!(err.raw_os_error(), Some(50 | 87)) => {
            format!("{step}失败，共享可能不支持无缓冲测速（{err}）。")
        }
        _ => format!("{step}失败：{err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, fs};

    #[test]
    fn transfers_both_directions_and_removes_only_the_temporary_file() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = env::temp_dir().join(format!("smb-benchmark-test-{nonce:x}"));
        fs::create_dir(&directory).unwrap();
        let existing = directory.join("existing.txt");
        fs::write(&existing, b"existing").unwrap();

        let mut updates = Vec::new();
        let result = measure(&directory, 2, |update| updates.push(update));
        let remaining = fs::read_dir(&directory).unwrap().count();
        let existing_data = fs::read(&existing).unwrap();
        fs::remove_file(existing).unwrap();
        fs::remove_dir(directory).unwrap();

        result.unwrap();
        assert_eq!(remaining, 1);
        assert_eq!(existing_data, b"existing");
        assert!(matches!(
            updates.as_slice(),
            [
                Update::Uploading,
                Update::Uploaded(upload),
                Update::Downloading,
                Update::Downloaded(download),
            ] if !upload.is_zero() && !download.is_zero()
        ));
    }
}
