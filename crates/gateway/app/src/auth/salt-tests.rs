use std::io::Read as _;

use super::*;

#[test]
fn a_written_salt_reads_back_and_leaves_the_rest_of_the_input() {
    let salt = HandoffSalt::generate();
    let mut written = Vec::new();
    salt.write_line(&mut written)
        .expect("writing to a Vec should succeed");
    written.extend_from_slice(b"what the watchdog reads");

    let mut input = written.as_slice();
    let read = HandoffSalt::read_line(&mut input).expect("the line should read back");

    assert_eq!(read.bytes(), salt.bytes());

    let mut rest = String::new();
    input
        .read_to_string(&mut rest)
        .expect("reading the rest should succeed");
    assert_eq!(
        rest, "what the watchdog reads",
        "only the salt's line is consumed"
    );
}

#[test]
fn a_line_that_is_not_64_hex_digits_reads_as_no_salt() {
    let plus = format!("+{}\n", "f".repeat(63));

    for line in ["", "\n", "abc\n", &"g".repeat(64), &plus] {
        assert!(
            HandoffSalt::read_line(&mut line.as_bytes()).is_none(),
            "{line:?} should not read as a salt"
        );
    }
}

#[test]
fn a_salt_never_prints_its_bytes() {
    assert_eq!(format!("{:?}", HandoffSalt::generate()), "HandoffSalt(..)");
}
