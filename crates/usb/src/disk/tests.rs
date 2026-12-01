//! The host side against a fake disk program that speaks the contract from
//! the device's side.
use super::*;
use std::sync::mpsc::{Receiver, Sender};

struct FakeOut(Sender<Vec<u8>>);
impl Outbound for FakeOut {
    fn write(&mut self, data: &[u8], _: &dyn Fn() -> bool) -> Result<(), Fault> {
        self.0.send(data.to_vec()).map_err(|_| Fault::new(Kind::Disconnected, "fake gone"))
    }
}

struct FakeIn(Receiver<Vec<u8>>);
impl Inbound for FakeIn {
    fn read(&mut self, timeout: Duration) -> Result<Vec<u8>, Fault> {
        match self.0.recv_timeout(timeout) {
            Ok(b) => Ok(b),
            Err(RecvTimeoutError::Timeout) => Err(Fault::new(Kind::Timeout, "quiet")),
            Err(RecvTimeoutError::Disconnected) => Err(Fault::new(Kind::Disconnected, "unplugged")),
        }
    }
}

/// A disk file of 1 MiB with a GPT header on 4096-byte sectors.
fn disk_file() -> (tempfile::TempDir, Disk) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("disk.img");
    let mut bytes = vec![0u8; 1 << 20];
    bytes[4096..4104].copy_from_slice(b"EFI PART");
    bytes[4096 + 56..4096 + 72].copy_from_slice(&[7u8; 16]);
    std::fs::write(&path, bytes).unwrap();
    let disk = Disk::open(&path).unwrap();
    (dir, disk)
}

fn request(kind: u16, handle: u64, offset: u64, length: u32, flags: u16) -> Vec<u8> {
    let mut out = REQUEST_MAGIC.to_be_bytes().to_vec();
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&handle.to_be_bytes());
    out.extend_from_slice(&offset.to_be_bytes());
    out.extend_from_slice(&length.to_be_bytes());
    out
}

/// Runs a session against what the fake sends after its Hello answer
/// (status STATUS); returns how it ended and everything the host sent.
fn session(disk: &Disk, status: u32, sends: Vec<Vec<u8>>, close: bool) -> (End, Vec<u8>) {
    let (host_tx, dev_rx) = mpsc::channel::<Vec<u8>>();
    let (dev_tx, host_rx) = mpsc::channel::<Vec<u8>>();
    let device = std::thread::spawn(move || {
        let hello = dev_rx.recv().unwrap();
        let mut answer = b"ORDK".to_vec();
        answer.extend_from_slice(&1u32.to_le_bytes());
        answer.extend_from_slice(&status.to_le_bytes());
        answer.extend_from_slice(&[0; 4]);
        answer.extend_from_slice(&hello[16..32]);
        dev_tx.send(answer).unwrap();
        for piece in sends {
            // Split oddly, as USB transfers may.
            let (a, b) = piece.split_at(piece.len() / 3);
            dev_tx.send(a.to_vec()).unwrap();
            dev_tx.send(b.to_vec()).unwrap();
        }
        let mut seen = hello;
        // Everything the host answers, until it lets the link go: a slow
        // fsync (a busy CI machine) may keep it quiet for a while.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match dev_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(more) => seen.extend_from_slice(&more),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if std::time::Instant::now() < deadline => {}
                Err(_) => break,
            }
        }
        if close {
            drop(dev_tx);
        } else {
            std::mem::forget(dev_tx);
        }
        seen
    });
    let end = serve_link(disk, FakeOut(host_tx), FakeIn(host_rx));
    (end, device.join().unwrap())
}

fn reply_of(handle: u64, error: u32) -> Vec<u8> {
    reply(handle, error)
}

#[test]
fn hello_names_the_disk_by_size_and_gpt_guid() {
    let (_dir, disk) = disk_file();
    let h = hello(&disk);
    assert_eq!(&h[..4], b"ORDK");
    assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(h[8..16].try_into().unwrap()), 1 << 20);
    assert_eq!(&h[16..], &[7u8; 16]);
}

#[test]
fn writes_reads_flush_and_trim_are_answered_from_the_file() {
    let (_dir, disk) = disk_file();
    let data: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
    let mut write = request(1, 1, 65536, 8192, 1);
    write.extend_from_slice(&data);
    let sends = vec![write, request(0, 2, 65536, 8192, 0), request(3, 3, 0, 0, 0), request(4, 4, 0, 4096, 0), request(2, 5, 0, 0, 0)];
    let (end, seen) = session(&disk, 0, sends, false);
    assert!(matches!(end, End::Detached), "{end:?}");
    let mut expected = hello(&disk).to_vec();
    expected.extend(reply_of(1, 0));
    expected.extend(reply_of(2, 0));
    expected.extend(&data);
    expected.extend(reply_of(3, 0));
    expected.extend(reply_of(4, 0));
    assert_eq!(seen, expected);
    let mut back = vec![0u8; 8192];
    disk.file.read_exact_at(&mut back, 65536).unwrap();
    assert_eq!(back, data);
}

#[test]
fn a_request_outside_the_disk_is_refused_with_einval() {
    let (_dir, disk) = disk_file();
    let (end, seen) = session(&disk, 0, vec![request(0, 9, (1 << 20) - 4096, 8192, 0)], true);
    assert!(matches!(end, End::Lost(_)), "{end:?}");
    assert_eq!(&seen[HELLO..], &reply_of(9, EINVAL)[..]);
}

#[test]
fn another_disk_is_reported_and_nothing_served() {
    let (_dir, disk) = disk_file();
    let (end, seen) = session(&disk, 1, vec![], true);
    assert!(matches!(end, End::Refused(Status::OtherDisk)), "{end:?}");
    assert_eq!(seen.len(), HELLO);
}

#[test]
fn a_file_without_whole_blocks_or_a_gpt_is_not_a_disk() {
    let dir = tempfile::tempdir().unwrap();
    let odd = dir.path().join("odd.img");
    std::fs::write(&odd, vec![0u8; 5000]).unwrap();
    assert!(Disk::open(&odd).is_err());
    let blank = dir.path().join("blank.img");
    std::fs::write(&blank, vec![0u8; 8192]).unwrap();
    assert!(Disk::open(&blank).is_err());
}
