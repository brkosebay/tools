//! LwVM against orchard's Python (`lwvm.py`): the headers in `tests/data`
//! are its tests' synthetic ones, and `lwvm.json` holds what it answers for
//! them (parse, free space, a new Linux entry).
use orchard_formats::lwvm::{self, Snapshot};
use serde_json::{json, Value};

const FULL: &[u8] = include_bytes!("data/lwvm-full.bin");
const SHRUNK: &[u8] = include_bytes!("data/lwvm-shrunk.bin");
const ALLOCATED: &[u8] = include_bytes!("data/lwvm-allocated.bin");

fn expected() -> Value {
    serde_json::from_str(include_str!("data/lwvm.json")).unwrap()
}

fn partition(p: &lwvm::Partition) -> Value {
    json!({
        "number": p.number, "type": p.kind, "partuuid": p.partuuid, "begin": p.begin, "end": p.end,
        "bytes": p.bytes, "attributes": p.attributes, "name": p.name,
        "extents": p.extents.iter().map(|e| json!({"logical": e.logical, "physical": e.physical, "bytes": e.bytes})).collect::<Vec<_>>(),
    })
}

fn snapshot(s: &Snapshot) -> Value {
    json!({
        "media_bytes": s.media_bytes, "chunk_bytes": s.chunk_bytes, "backup_offset": s.backup_offset,
        "partitions": s.partitions.iter().map(partition).collect::<Vec<_>>(),
    })
}

fn pairs(runs: &[(u64, u64)]) -> Value {
    json!(runs.iter().map(|&(a, b)| json!([a, b])).collect::<Vec<_>>())
}

#[test]
fn headers_read_as_python_reads_them() {
    for (name, header) in [("full", FULL), ("shrunk", SHRUNK)] {
        let want = &expected()[name];
        let read = lwvm::parse(header, header, want["media_bytes"].as_u64()).unwrap();
        let mut theirs = want["snapshot"].clone();
        // Python also records the header's hash, which is not part of the reading.
        theirs.as_object_mut().unwrap().remove("header_sha256");
        assert_eq!(snapshot(&read), theirs, "{name}");
        assert_eq!(pairs(&lwvm::free_runs(header, &read)), want["free_runs"], "{name}");
        // Python gave a new entry the virtual space up to the media's end; iOS
        // allows eight chunks less (lwvm::virtual_end), so the room and the
        // free space part from Python's: none left on the full medium, 345
        // chunks rather than 352 on the shrunk one.
        let (begin, room) = lwvm::virtual_room(&read);
        assert_eq!(begin, want["virtual_room"][0].as_u64().unwrap(), "{name}");
        let ios_room = lwvm::virtual_end(&read).saturating_sub(begin);
        assert_eq!(room, ios_room, "{name}");
        let free_space = pairs(&lwvm::free_space(header, &read));
        match name {
            "full" => assert_eq!((room, free_space), (0, json!([])), "{name}"),
            _ => assert_eq!((room / read.chunk_bytes, free_space), (345, json!([[601, 345]])), "{name}"),
        }
    }
}

#[test]
fn a_new_linux_entry_is_the_header_python_writes_within_ios_room() {
    let want = &expected()["allocate"];
    let (uuid, first) = (want["uuid"].as_str().unwrap(), want["first"].as_u64().unwrap());
    // Python's entry (352 chunks) ends past what iOS allows: iOS would fail
    // the whole header and wait for its root device.
    assert!(lwvm::allocate_free(SHRUNK, SHRUNK, uuid, first, want["chunks"].as_u64().unwrap()).is_err());
    let after = lwvm::parse(ALLOCATED, ALLOCATED, None).unwrap();
    assert!(after.partitions.last().unwrap().end > lwvm::virtual_end(&after));
    // The same entry over the 345 chunks iOS allows: Python's header but for
    // the entry's end, its last seven chunks (free again) and the checksum.
    let (header, made) = lwvm::allocate_free(SHRUNK, SHRUNK, uuid, first, 345).unwrap();
    let mine = lwvm::parse(&header, &header, None).unwrap();
    assert!(mine.partitions.iter().all(|p| p.end <= lwvm::virtual_end(&mine)));
    let mut theirs = want["partition"].clone();
    let chunk = mine.chunk_bytes;
    theirs["end"] = json!(theirs["begin"].as_u64().unwrap() + 345 * chunk);
    theirs["bytes"] = json!(345 * chunk);
    theirs["extents"][0]["bytes"] = json!(345 * chunk);
    assert_eq!(partition(&made), theirs);
    let differ: Vec<usize> = (0..lwvm::HEADER_BYTES).filter(|&i| header[i] != ALLOCATED[i]).collect();
    assert!(differ.iter().all(|&i| (0x2c..0x30).contains(&i) || (0x200 + 2 * 0x80 + 0x28..0x200 + 2 * 0x80 + 0x30).contains(&i) || i >= 0x800));
}

#[test]
fn what_is_not_a_sound_header_or_free_space_is_refused() {
    let mut torn = FULL.to_vec();
    torn[0x300] ^= 1;
    assert!(lwvm::parse(&torn, &torn, None).is_err(), "a changed header keeps its old checksum");
    assert!(lwvm::parse(FULL, &torn, None).is_err(), "the copies differ");
    assert!(lwvm::parse(FULL, FULL, Some(1 << 20)).is_err(), "another medium size");
    let id = "44444444-5555-4666-8777-888888888888";
    // No free chunk on the full medium; chunk 1 of the shrunk one is taken.
    assert!(lwvm::allocate_free(FULL, FULL, id, 601, 1).is_err());
    assert!(lwvm::allocate_free(SHRUNK, SHRUNK, id, 1, 4).is_err());
    assert!(lwvm::allocate_free(SHRUNK, SHRUNK, id, 601, 353).is_err());
    let taken = lwvm::parse(SHRUNK, SHRUNK, None).unwrap().partitions[0].partuuid.clone();
    assert!(lwvm::allocate_free(SHRUNK, SHRUNK, &taken, 601, 1).is_err());
}
