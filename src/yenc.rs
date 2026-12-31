//! The yEnc encoder.

/// Encoded characters on a line. An escape pair is not split, so a line may
/// hold one more.
const LINE: usize = 128;

/// One article's share of a file.
pub struct Part<'a> {
    pub name: &'a str,
    pub file_size: u64,
    /// From 1.
    pub number: u32,
    pub total: u32,
    /// Where `data` starts in the file.
    pub offset: u64,
    pub data: &'a [u8],
}

/// The article body of a part. Lines end in CRLF.
pub fn encode(part: &Part) -> Vec<u8> {
    let Part {
        name,
        file_size,
        number,
        total,
        offset,
        data,
    } = *part;
    let size = data.len();
    let crc = crc32fast::hash(data);
    let (header, footer) = if total == 1 {
        (
            format!("=ybegin line={LINE} size={file_size} name={name}\r\n"),
            format!("=yend size={size} crc32={crc:08x}\r\n"),
        )
    } else {
        let begin = offset + 1;
        let end = offset + size as u64;
        (
            format!(
                "=ybegin part={number} total={total} line={LINE} size={file_size} name={name}\r\n\
                 =ypart begin={begin} end={end}\r\n"
            ),
            format!("=yend size={size} part={number} pcrc32={crc:08x}\r\n"),
        )
    };

    // Room for a few escapes and the line ends.
    let mut body = Vec::with_capacity(header.len() + size + size / 32 + footer.len());
    body.extend_from_slice(header.as_bytes());
    push_lines(&mut body, data);
    body.extend_from_slice(footer.as_bytes());
    body
}

fn push_lines(body: &mut Vec<u8>, data: &[u8]) {
    let mut column = 0;
    for (index, &byte) in data.iter().enumerate() {
        let value = byte.wrapping_add(42);
        let escape = match value {
            0 | b'\n' | b'\r' | b'=' => true,
            b'\t' | b' ' => column == 0 || column == LINE - 1 || index == data.len() - 1,
            b'.' => column == 0,
            _ => false,
        };
        if escape {
            body.extend_from_slice(&[b'=', value.wrapping_add(64)]);
            column += 2;
        } else {
            body.push(value);
            column += 1;
        }
        if column >= LINE {
            body.extend_from_slice(b"\r\n");
            column = 0;
        }
    }
    if column > 0 {
        body.extend_from_slice(b"\r\n");
    }
}

/// How many articles a file takes, an empty one included.
pub fn parts(file_size: u64, article_size: u64) -> u32 {
    file_size.div_ceil(article_size).max(1) as u32
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn single(data: &[u8]) -> Vec<u8> {
        encode(&Part {
            name: "a",
            file_size: data.len() as u64,
            number: 1,
            total: 1,
            offset: 0,
            data,
        })
    }

    /// The encoded lines, without the header, the footer and the CRLFs.
    fn lines(body: &[u8]) -> Vec<Vec<u8>> {
        let mut lines: Vec<Vec<u8>> = body
            .split(|&byte| byte == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line).to_vec())
            .filter(|line| !line.is_empty())
            .collect();
        lines.retain(|line| !line.starts_with(b"=y"));
        lines
    }

    /// The input byte that yEnc's addition turns into `value`.
    fn input(value: u8) -> u8 {
        value.wrapping_sub(42)
    }

    /// The first line of `value` at `position` among bytes that need no
    /// escape.
    fn encoded_at(value: u8, position: usize) -> Vec<u8> {
        let mut data = vec![input(b'A'); 3];
        data[position] = input(value);
        lines(&single(&data)).remove(0)
    }

    #[test]
    fn encodes_known_bytes() {
        assert_eq!(
            single(&[0x00]),
            b"=ybegin line=128 size=1 name=a\r\n*\r\n=yend size=1 crc32=d202ef8d\r\n"
        );
    }

    #[test]
    fn empty_file() {
        assert_eq!(
            single(&[]),
            b"=ybegin line=128 size=0 name=a\r\n=yend size=0 crc32=00000000\r\n"
        );
    }

    #[test]
    fn escapes_nul() {
        assert_eq!(encoded_at(0, 1), b"A=@A");
    }

    #[test]
    fn escapes_lf() {
        assert_eq!(encoded_at(b'\n', 1), b"A=JA");
    }

    #[test]
    fn escapes_cr() {
        assert_eq!(encoded_at(b'\r', 1), b"A=MA");
    }

    #[test]
    fn escapes_equals() {
        assert_eq!(encoded_at(b'=', 1), b"A=}A");
    }

    #[test]
    fn escapes_tab_at_line_start_and_end_only() {
        assert_eq!(encoded_at(b'\t', 0), b"=IAA");
        assert_eq!(encoded_at(b'\t', 1), b"A\tA");
        assert_eq!(encoded_at(b'\t', 2), b"AA=I");
    }

    #[test]
    fn escapes_space_at_line_start_and_end_only() {
        assert_eq!(encoded_at(b' ', 0), b"=`AA");
        assert_eq!(encoded_at(b' ', 1), b"A A");
        assert_eq!(encoded_at(b' ', 2), b"AA=`");
    }

    #[test]
    fn escapes_dot_at_line_start_only() {
        assert_eq!(encoded_at(b'.', 0), b"=nAA");
        assert_eq!(encoded_at(b'.', 1), b"A.A");
        assert_eq!(encoded_at(b'.', 2), b"AA.");
    }

    #[test]
    fn escapes_at_the_edges_of_a_full_line() {
        // A space as the 128th character of the first line and as the first
        // of the second.
        let mut data = vec![input(b'A'); 130];
        data[127] = input(b' ');
        data[128] = input(b' ');
        let lines = lines(&single(&data));
        assert_eq!(lines[0].len(), 129);
        assert!(lines[0].ends_with(b"A=`"));
        assert_eq!(lines[1], b"=`A");
    }

    #[test]
    fn line_length() {
        let lines = lines(&single(&[0x01; 1000]));
        let lengths: Vec<usize> = lines.iter().map(Vec::len).collect();
        assert_eq!(lengths, [128, 128, 128, 128, 128, 128, 128, 104]);
    }

    #[test]
    fn multipart_header() {
        let data = vec![7; 716_800];
        let body = encode(&Part {
            name: "h.7z",
            file_size: 2_000_000,
            number: 2,
            total: 3,
            offset: 716_800,
            data: &data,
        });
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with(
            "=ybegin part=2 total=3 line=128 size=2000000 name=h.7z\r\n\
             =ypart begin=716801 end=1433600\r\n"
        ));
        let crc = crc32fast::hash(&data);
        assert!(text.ends_with(&format!(
            "\r\n=yend size=716800 part=2 pcrc32={crc:08x}\r\n"
        )));
    }

    #[test]
    fn part_counts() {
        assert_eq!(parts(0, 716_800), 1);
        assert_eq!(parts(1, 716_800), 1);
        assert_eq!(parts(716_800, 716_800), 1);
        assert_eq!(parts(716_801, 716_800), 2);
    }

    proptest! {
        #[test]
        fn round_trip(
            data in proptest::collection::vec(any::<u8>(), 0..=4096),
            before in 0u64..4096,
            after in 0u64..4096,
            (total, number) in prop_oneof![Just(1u32), 2u32..=2000]
                .prop_flat_map(|total| (Just(total), 1..=total)),
        ) {
            // A file of one part is all there is of the file.
            let (before, after) = if total == 1 { (0, 0) } else { (before, after) };
            let body = encode(&Part {
                name: "a",
                file_size: before + data.len() as u64 + after,
                number,
                total,
                offset: before,
                data: &data,
            });

            let text = String::from_utf8_lossy(&body);
            let (header, footer) = if total == 1 {
                ("=ybegin line=128 ".to_string(), " crc32=".to_string())
            } else {
                (
                    format!("=ybegin part={number} total={total} line=128 "),
                    format!(" part={number} pcrc32="),
                )
            };
            prop_assert!(text.starts_with(&header));
            prop_assert!(text.contains(&footer));

            // The decoder checks the size and the CRC and writes the part at
            // its offset.
            let folder = tempfile::tempdir().unwrap();
            let decoded = yenc::DecodeOptions::new(folder.path())
                .decode_stream(&body[..])
                .unwrap();
            let written = std::fs::read(decoded).unwrap();
            // Nothing is written for no bytes, so nothing is padded either.
            let start = if data.is_empty() { 0 } else { before as usize };
            prop_assert_eq!(&written[start..], &data[..]);

            for line in body.split(|&byte| byte == b'\n') {
                prop_assert!(!line.starts_with(b"."));
            }
            for line in lines(&body) {
                prop_assert!(line.len() <= 129);
                prop_assert!(!line.contains(&0));
                prop_assert!(!matches!(line.first(), Some(b'\t' | b' ')));
                prop_assert!(!matches!(line.last(), Some(b'\t' | b' ')));
            }
        }
    }
}
