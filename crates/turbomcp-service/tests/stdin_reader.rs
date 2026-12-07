//! The process's stdin outlives any one reader of it. A server that stops
//! serving stdio (its shutdown token fired) and serves it again gets a
//! second reader, which takes over where the first stopped.
//!
//! Stdin is the process's own, so the test runs itself again as a child
//! whose stdin is a pipe this process holds open: a reader thread blocked
//! in `read` on it is the case that matters, and a terminal or `/dev/null`
//! would not reproduce it.

#![cfg(feature = "stdio")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Command, Stdio};

use tokio::io::AsyncBufReadExt as _;
use turbomcp_service::io::StdinReader;

const CHILD: &str = "TURBOMCP_STDIN_READER_CHILD";
const NAME: &str = "a_second_reader_takes_over_from_a_dropped_one";

#[test]
fn a_second_reader_takes_over_from_a_dropped_one() {
    if std::env::var_os(CHILD).is_some() {
        child();
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    let said = |out: &mut BufReader<_>, line: &mut String| loop {
        line.clear();
        assert!(out.read_line(line).unwrap() > 0, "the child ended early");
        // libtest may print the test's name ahead of it on the same line.
        if let Some(at) = line.find("child: ") {
            break line[at + "child: ".len()..].trim().to_owned();
        }
    };
    // The first reader was dropped while its thread waited on this pipe.
    assert_eq!(said(&mut out, &mut line), "second reader started");
    stdin.write_all(b"hello\n").unwrap();
    stdin.flush().unwrap();
    assert_eq!(said(&mut out, &mut line), "read hello");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

fn child() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        drop(StdinReader::try_new().expect("the first reader"));
        let second = match StdinReader::try_new() {
            Ok(reader) => reader,
            Err(e) => {
                println!("child: second reader refused: {e}");
                return;
            }
        };
        println!("child: second reader started");
        let mut line = String::new();
        tokio::io::BufReader::new(second)
            .read_line(&mut line)
            .await
            .unwrap();
        println!("child: read {}", line.trim());
    });
}
