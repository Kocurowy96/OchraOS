// SPDX-License-Identifier: GPL-2.0-only

//! Self-test of what the log makes of text that is not the kernel's own ([`crate::logger`]). That
//! the lines with such text use it is checked with a program (`userspace/checks/logname.c`).

use alloc::format;
use alloc::string::String;

use crate::logger::{Foreign, Message};

pub fn check_log() {
    // Every character that can do something to a terminal, or that `char::is_control` knows:
    // those below the space, DEL, and the second group from 0x80 on.
    let control: String = (0..=0x9f).filter_map(char::from_u32).collect();
    let control: String = control.chars().filter(|c| c.is_control()).collect();
    assert_eq!(control.chars().count(), 65, "self-test log: the characters");
    for character in control.chars() {
        let text = format!("a{character}b");
        // Both have to do it alone.
        let foreign = format!("{}", Foreign(&text));
        let message = format!("{}", Message(&format_args!("{text}")));
        for shown in [&foreign, &message] {
            assert!(
                shown.starts_with("a\\")
                    && shown.ends_with('b')
                    && shown.chars().all(|c| c.is_ascii_graphic()),
                "self-test log: {character:?} became {shown:?}"
            );
        }
    }

    let shown = |text: &str| {
        let foreign = Foreign(text);
        // As the logger does it: what the first has written, the second must leave alone.
        format!("{}", Message(&format_args!("<{foreign}>")))
    };
    let pairs = [
        ("/bin/sh", "</bin/sh>"),
        (
            "za\u{17c}\u{f3}\u{142}\u{107} 'a' \"b\"",
            "<za\u{17c}\u{f3}\u{142}\u{107} 'a' \"b\">",
        ),
        ("a\nb", r"<a\nb>"),
        // The same to look at, if the backslash were not doubled.
        (r"a\nb", r"<a\\nb>"),
        ("\u{1b}[2K\u{9b}2K", r"<\u{1b}[2K\u{9b}2K>"),
        // Turns the direction around; takes no room.
        ("a\u{202e}b\u{200b}c", r"<a\u{202e}b\u{200b}c>"),
    ];
    for (text, wanted) in pairs {
        assert_eq!(shown(text), wanted, "self-test log");
    }
    let hundred = "x".repeat(100);
    assert_eq!(shown(&hundred), format!("<{hundred}>"), "self-test log");
    assert_eq!(
        shown(&"x".repeat(101)),
        format!("<{hundred}\u{2026}>"),
        "self-test log: a long name"
    );
    // What somebody has forgotten: that the logger does not let it through shows only in the log.
    log::info!("self-test log: ok, forgotten: {}", "\n\u{1b}[2K\u{9b}2K");
}
