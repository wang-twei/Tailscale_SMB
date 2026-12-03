use std::{
    io::{self, Read, Write},
    net::{SocketAddrV4, TcpListener, TcpStream},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use crate::{benchmark::fill_block, SPEED_TEST_SIZES};

pub const DEFAULT_PORT: u16 = 52170;
const MAGIC: &[u8; 8] = b"TSMBLAN1";
const BLOCK_SIZE: usize = 256 * 1024;
const MIB: usize = 1024 * 1024;
const WAIT_TIMEOUT: Duration = Duration::from_secs(120);
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

pub enum Update {
    Status(&'static str),
    Measured {
        direction: Direction,
        size_mib: u32,
        elapsed: Duration,
    },
}

pub fn connect(
    address: SocketAddrV4,
    size_mib: u32,
    stop: &AtomicBool,
    mut report: impl FnMut(Update),
) -> Result<(), String> {
    let stream = TcpStream::connect_timeout(&address.into(), Duration::from_secs(3))
        .map_err(|err| format!("连接接收端失败。请检查 IP、端口及接收端是否在等待（{err}）。"))?;
    let mut wire =
        Connection::new(stream, stop).map_err(|err| format!("设置测试连接失败：{err}"))?;
    report(Update::Status("正在与接收端握手…"));
    exchange_as_client(&mut wire, size_mib, report)
}

pub fn receive(
    address: SocketAddrV4,
    stop: &AtomicBool,
    report: impl FnMut(Update),
) -> Result<(), String> {
    let listener = TcpListener::bind(address)
        .map_err(|err| format!("开启接收失败。请检查本机 IP 及端口是否被占用（{err}）。"))?;
    receive_once(listener, stop, report)
}

fn receive_once(
    listener: TcpListener,
    stop: &AtomicBool,
    mut report: impl FnMut(Update),
) -> Result<(), String> {
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("设置接收端失败：{err}"))?;
    report(Update::Status("正在等待发起端连接，最多 2 分钟…"));
    let started = Instant::now();
    let stream = loop {
        if stop.load(Ordering::Relaxed) {
            return Err("已停止测速。".into());
        }
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if started.elapsed() >= WAIT_TIMEOUT {
                    return Err("等待连接超时，请重新开启接收。".into());
                }
                thread::sleep(Duration::from_millis(40));
            }
            Err(err) => return Err(format!("接收连接失败：{err}")),
        }
    };
    drop(listener);
    let mut wire =
        Connection::new(stream, stop).map_err(|err| format!("设置测试连接失败：{err}"))?;
    report(Update::Status("正在与发起端握手…"));
    exchange_as_receiver(&mut wire, report)
}

fn exchange_as_client(
    wire: &mut Connection<'_>,
    size_mib: u32,
    mut report: impl FnMut(Update),
) -> Result<(), String> {
    let mut header = [0_u8; 12];
    header[..8].copy_from_slice(MAGIC);
    header[8..].copy_from_slice(&size_mib.to_be_bytes());
    wire.write_all(&header)
        .map_err(|err| format!("发送测试请求失败：{err}"))?;
    let mut ready = [0];
    wire.read_exact(&mut ready)
        .map_err(|err| format!("接收端握手失败：{err}"))?;
    if &ready != b"R" {
        return Err("接收端协议不兼容，请使用同一版本的工具。".into());
    }

    let mut block = vec![0; BLOCK_SIZE];
    report(Update::Status("正在上传局域网测试数据…"));
    send_payload(wire, size_mib, &mut block).map_err(|err| format!("上传失败：{err}"))?;
    let elapsed = read_time(wire).map_err(|err| format!("读取上传结果失败：{err}"))?;
    report(Update::Measured {
        direction: Direction::Upload,
        size_mib,
        elapsed,
    });

    report(Update::Status("正在下载局域网测试数据…"));
    let elapsed =
        receive_payload(wire, size_mib, &mut block).map_err(|err| format!("下载失败：{err}"))?;
    report(Update::Measured {
        direction: Direction::Download,
        size_mib,
        elapsed,
    });
    write_time(wire, elapsed).map_err(|err| format!("返回测试结果失败：{err}"))
}

fn exchange_as_receiver(
    wire: &mut Connection<'_>,
    mut report: impl FnMut(Update),
) -> Result<(), String> {
    let mut header = [0_u8; 12];
    wire.read_exact(&mut header)
        .map_err(|err| format!("读取测试请求失败：{err}"))?;
    let size_mib = u32::from_be_bytes(header[8..].try_into().expect("固定长度请求"));
    if &header[..8] != MAGIC || !SPEED_TEST_SIZES.contains(&size_mib) {
        return Err("不支持此测试请求，请使用同一版本的工具。".into());
    }
    let mut block = vec![0; BLOCK_SIZE];
    wire.write_all(b"R")
        .map_err(|err| format!("确认测试请求失败：{err}"))?;

    report(Update::Status("正在接收局域网测试数据…"));
    let elapsed =
        receive_payload(wire, size_mib, &mut block).map_err(|err| format!("下载失败：{err}"))?;
    report(Update::Measured {
        direction: Direction::Download,
        size_mib,
        elapsed,
    });
    write_time(wire, elapsed).map_err(|err| format!("返回测试结果失败：{err}"))?;

    report(Update::Status("正在向发起端上传测试数据…"));
    send_payload(wire, size_mib, &mut block).map_err(|err| format!("上传失败：{err}"))?;
    let elapsed = read_time(wire).map_err(|err| format!("读取上传结果失败：{err}"))?;
    report(Update::Measured {
        direction: Direction::Upload,
        size_mib,
        elapsed,
    });
    Ok(())
}

fn send_payload(wire: &mut Connection<'_>, size_mib: u32, block: &mut [u8]) -> io::Result<()> {
    let mut seed = 0x52ca_72a9_17ef_3d08;
    fill_block(block, &mut seed);
    for _ in 0..size_mib as usize * (MIB / BLOCK_SIZE) {
        wire.write_all(block)?;
    }
    Ok(())
}

fn receive_payload(
    wire: &mut Connection<'_>,
    size_mib: u32,
    block: &mut [u8],
) -> io::Result<Duration> {
    // 从首字节到达开始计时，排除两端启动和分配缓冲区的时间。
    wire.read_exact(&mut block[..1])?;
    let started = Instant::now();
    let mut remaining = size_mib as usize * MIB - 1;
    while remaining != 0 {
        let count = remaining.min(block.len());
        wire.read_exact(&mut block[..count])?;
        remaining -= count;
    }
    Ok(started.elapsed().max(Duration::from_nanos(1)))
}

fn read_time(wire: &mut Connection<'_>) -> io::Result<Duration> {
    let mut bytes = [0; 8];
    wire.read_exact(&mut bytes)?;
    let nanos = u64::from_be_bytes(bytes);
    if nanos == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "无效的测速耗时"));
    }
    Ok(Duration::from_nanos(nanos))
}

fn write_time(wire: &mut Connection<'_>, elapsed: Duration) -> io::Result<()> {
    let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
    wire.write_all(&nanos.to_be_bytes())
}

struct Connection<'a> {
    stream: TcpStream,
    stop: &'a AtomicBool,
}

impl<'a> Connection<'a> {
    fn new(stream: TcpStream, stop: &'a AtomicBool) -> io::Result<Self> {
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(IDLE_TIMEOUT))?;
        stream.set_write_timeout(Some(IDLE_TIMEOUT))?;
        Ok(Self { stream, stop })
    }

    fn transfer(
        &mut self,
        action: impl FnOnce(&mut TcpStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "测速已停止",
            ));
        }
        action(&mut self.stream).map_err(|err| match err.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                io::Error::new(io::ErrorKind::TimedOut, "5 秒内没有收到网络数据或写入进展")
            }
            _ => err,
        })
    }
}

impl Read for Connection<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.transfer(|stream| stream.read(buffer))
    }
}

impl Write for Connection<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.transfer(|stream| stream.write(buffer))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr};

    fn address(listener: &TcpListener) -> SocketAddrV4 {
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            panic!("预计使用 IPv4 回环");
        };
        address
    }

    #[test]
    fn measures_both_directions_with_matching_times_at_each_end() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = address(&listener);
        let receiver = thread::spawn(move || {
            let mut timings = Vec::new();
            receive_once(listener, &AtomicBool::new(false), |update| {
                if let Update::Measured {
                    direction,
                    size_mib,
                    elapsed,
                } = update
                {
                    timings.push((direction, size_mib, elapsed));
                }
            })
            .unwrap();
            timings
        });
        let mut client = Vec::new();
        connect(address, 8, &AtomicBool::new(false), |update| {
            if let Update::Measured {
                direction,
                size_mib,
                elapsed,
            } = update
            {
                client.push((direction, size_mib, elapsed));
            }
        })
        .unwrap();
        let receiver = receiver.join().unwrap();
        assert!(matches!(
            client.as_slice(),
            [(Direction::Upload, 8, _), (Direction::Download, 8, _)]
        ));
        assert_eq!(
            receiver,
            [
                (Direction::Download, 8, client[0].2),
                (Direction::Upload, 8, client[1].2)
            ]
        );
        assert!(client.iter().all(|(_, _, elapsed)| !elapsed.is_zero()));
    }

    #[test]
    fn stopping_the_receiver_releases_its_listener() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = address(&listener);
        let error = receive_once(listener, &AtomicBool::new(true), |_| {}).unwrap_err();
        assert_eq!(error, "已停止测速。");
        assert!(TcpListener::bind(address).is_ok());
    }

    #[test]
    fn rejects_unrecognized_requests_before_transferring_payload() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = address(&listener);
        let receiver = thread::spawn(move || {
            receive_once(listener, &AtomicBool::new(false), |update| {
                assert!(matches!(update, Update::Status(_)));
            })
        });
        let mut client = TcpStream::connect(address).unwrap();
        client.write_all(b"WRONGVER\0\0\0\x08").unwrap();
        let err = receiver.join().unwrap().unwrap_err();
        assert!(err.contains("不支持此测试请求"));
    }
}
