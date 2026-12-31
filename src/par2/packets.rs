//! The packets of the Parity Volume Set Specification 2.0.

use md5::{Digest, Md5};

use super::CREATOR;
use crate::types::PostFile;

type Sum = [u8; 16];

const HEADER_SIZE: u64 = 64;
const MAIN: Sum = *b"PAR 2.0\0Main\0\0\0\0";
const FILE: Sum = *b"PAR 2.0\0FileDesc";
const CHECKSUMS: Sum = *b"PAR 2.0\0IFSC\0\0\0\0";
const RECOVERY: Sum = *b"PAR 2.0\0RecvSlic";
const CREATED_BY: Sum = *b"PAR 2.0\0Creator\0";

/// The size of a recovery slice's packet.
pub fn recovery_size(slice_size: u64) -> u64 {
    RECOVERY_HEAD + slice_size
}

/// The size of the packets that every recovery file holds.
pub fn common_size(volumes: &[PostFile], slice_size: u64) -> u64 {
    let main = HEADER_SIZE + 12 + 16 * volumes.len() as u64;
    let creator = HEADER_SIZE + padded_size(CREATOR);
    let volumes = volumes.iter().map(|volume| {
        let file = HEADER_SIZE + 56 + padded_size(&volume.name);
        let checksums = HEADER_SIZE + 16 + 20 * volume.size.div_ceil(slice_size);
        file + checksums
    });
    main + volumes.sum::<u64>() + creator
}

fn padded_size(text: &str) -> u64 {
    text.len().next_multiple_of(4) as u64
}

/// What the packets say about one volume.
pub struct FileSums {
    pub name: String,
    pub size: u64,
    pub md5: Sum,
    /// The MD5 of its first `START` bytes.
    pub start: Sum,
    /// The MD5 and the CRC-32 of each slice, the last one padded with zeros.
    pub slices: Vec<(Sum, u32)>,
}

/// How much of a file its ID is made from.
pub const START: u64 = 16 * 1024;

impl FileSums {
    fn id(&self) -> Sum {
        Md5::new()
            .chain_update(self.start)
            .chain_update(self.size.to_le_bytes())
            .chain_update(&self.name)
            .finalize()
            .into()
    }

    /// Files are sorted by this in the main packet, and their slices numbered
    /// in that order.
    pub fn order(&self) -> u128 {
        u128::from_le_bytes(self.id())
    }
}

/// The ID of the recovery set, and the packets that every recovery file holds:
/// main, description and checksums of each file, creator. `files` are in their
/// order.
pub fn common(slice_size: u64, files: &[FileSums]) -> (Sum, Vec<u8>) {
    let mut main = slice_size.to_le_bytes().to_vec();
    main.extend((files.len() as u32).to_le_bytes());
    main.extend(files.iter().flat_map(FileSums::id));
    let set = Md5::digest(&main).into();

    let mut packets = packet(set, MAIN, &main);
    for file in files {
        let mut description = file.id().to_vec();
        description.extend(file.md5);
        description.extend(file.start);
        description.extend(file.size.to_le_bytes());
        description.extend(padded(&file.name));
        packets.extend(packet(set, FILE, &description));

        let mut checksums = file.id().to_vec();
        for (md5, crc) in &file.slices {
            checksums.extend(md5);
            checksums.extend(crc.to_le_bytes());
        }
        packets.extend(packet(set, CHECKSUMS, &checksums));
    }
    packets.extend(packet(set, CREATED_BY, &padded(CREATOR)));
    (set, packets)
}

fn padded(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize(padded_size(text) as usize, 0);
    bytes
}

fn packet(set: Sum, kind: Sum, body: &[u8]) -> Vec<u8> {
    let md5 = checksum(set, kind).chain_update(body);
    let mut packet = header(set, kind, body.len() as u64, md5);
    packet.extend(body);
    packet
}

/// A packet's checksum up to where its body starts.
fn checksum(set: Sum, kind: Sum) -> Md5 {
    Md5::new().chain_update(set).chain_update(kind)
}

fn header(set: Sum, kind: Sum, body_size: u64, md5: Md5) -> Vec<u8> {
    let mut header = b"PAR2\0PKT".to_vec();
    header.extend((HEADER_SIZE + body_size).to_le_bytes());
    header.extend(md5.finalize());
    header.extend(set);
    header.extend(kind);
    header
}

/// The packet of a recovery slice. The slice is written as it is computed, and
/// the checksum over it goes in front, so the head comes last.
pub struct RecoveryPacket {
    set: Sum,
    exponent: u32,
    md5: Md5,
}

/// The size of what comes before the slice in its packet.
pub const RECOVERY_HEAD: u64 = HEADER_SIZE + 4;

impl RecoveryPacket {
    pub fn new(set: Sum, exponent: u32) -> Self {
        let md5 = checksum(set, RECOVERY).chain_update(exponent.to_le_bytes());
        Self { set, exponent, md5 }
    }

    /// Takes the next bytes of the slice.
    pub fn update(&mut self, slice: &[u8]) {
        self.md5.update(slice);
    }

    pub fn head(self, slice_size: u64) -> Vec<u8> {
        let mut head = header(self.set, RECOVERY, 4 + slice_size, self.md5);
        head.extend(self.exponent.to_le_bytes());
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64, slices: usize) -> FileSums {
        FileSums {
            name: name.into(),
            size,
            md5: [1; 16],
            start: [2; 16],
            slices: vec![([3; 16], 0x0403_0201); slices],
        }
    }

    /// Takes a file apart into the type and the body of each packet, checking
    /// the rest of each header.
    fn read(mut bytes: &[u8], set: Sum) -> Vec<(Sum, Vec<u8>)> {
        let mut packets = Vec::new();
        while !bytes.is_empty() {
            let size = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
            assert_eq!(&bytes[..8], b"PAR2\0PKT");
            assert_eq!(size % 4, 0);
            assert_eq!(bytes[16..32], *Md5::digest(&bytes[32..size]));
            assert_eq!(bytes[32..48], set);
            packets.push((bytes[48..64].try_into().unwrap(), bytes[64..size].into()));
            bytes = &bytes[size..];
        }
        packets
    }

    #[test]
    fn file_id() {
        let file = file("h.7z.001", 300, 3);
        let mut hashed = vec![2; 16];
        hashed.extend([0x2C, 1, 0, 0, 0, 0, 0, 0]);
        hashed.extend(b"h.7z.001");
        assert_eq!(file.id(), *Md5::digest(hashed));
    }

    #[test]
    fn files_are_in_the_order_of_their_ids_last_byte_first() {
        let mut files: Vec<FileSums> = (0..20).map(|n| file(&format!("h{n}"), 8, 2)).collect();
        files.sort_by_key(FileSums::order);
        let ids = files.iter().map(|file| {
            let mut id = file.id();
            id.reverse();
            id
        });
        assert!(ids.is_sorted());
    }

    #[test]
    fn common_packets() {
        let files = [file("h.7z.001", 300, 3), file("h.7z", 5, 1)];
        let (set, bytes) = common(128, &files);
        let packets = read(&bytes, set);
        let kinds: Vec<Sum> = packets.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, [MAIN, FILE, CHECKSUMS, FILE, CHECKSUMS, CREATED_BY]);

        let mut main = vec![128, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0];
        main.extend(files[0].id());
        main.extend(files[1].id());
        assert_eq!(packets[0].1, main);
        assert_eq!(set, *Md5::digest(main));

        let mut described = files[1].id().to_vec();
        described.extend([1; 16]);
        described.extend([2; 16]);
        described.extend([5, 0, 0, 0, 0, 0, 0, 0]);
        described.extend(b"h.7z");
        assert_eq!(packets[3].1, described);

        let mut checksums = files[1].id().to_vec();
        checksums.extend([3; 16]);
        checksums.extend([1, 2, 3, 4]);
        assert_eq!(packets[4].1, checksums);
        // Filled up to a multiple of 4.
        let creator = b"Created by par2cmdline version 0.8.1.\0\0\0";
        assert_eq!(packets[5].1, creator);
    }

    /// A name is padded with zeros, and `common_size` counts them.
    #[test]
    fn sizes() {
        let names = ["h", "hh.7z", "hh.7z.001"];
        let files = names.map(|name| file(name, 9, 3));
        let volumes = names.map(|name| PostFile {
            name: name.into(),
            size: 9,
        });
        let (set, bytes) = common(4, &files);
        assert_eq!(bytes.len() as u64, common_size(&volumes, 4));
        assert_eq!(read(&bytes, set)[1].1[56..], *b"h\0\0\0");
    }

    #[test]
    fn recovery_packet() {
        let mut packet = RecoveryPacket::new([7; 16], 258);
        packet.update(b"abcd");
        packet.update(b"efgh");
        let mut bytes = packet.head(8);
        bytes.extend(b"abcdefgh");
        assert_eq!(bytes.len() as u64, recovery_size(8));
        let body = b"\x02\x01\0\0abcdefgh".to_vec();
        assert_eq!(read(&bytes, [7; 16]), [(RECOVERY, body)]);
    }
}
