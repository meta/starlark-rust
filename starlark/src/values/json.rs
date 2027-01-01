/*
 * Copyright 2018 The Starlark in Rust Authors.
 * Copyright (c) Facebook, Inc. and its affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Writing a value as JSON text.

use std::io;

use serde::Serialize;
use serde_json::ser::Formatter;

/// Compact JSON, with `U+2028` and `U+2029` written as `\u2028` and `\u2029`.
///
/// Both are ordinary characters in a JSON string and line terminators in JavaScript, so a
/// consumer that evaluates the text as JavaScript, as a `<script>` body or JSONP does, sees
/// a string literal that ends early. Escaping them is still JSON that decodes to the same
/// string, so the value a program reads back does not change. Go's `encoding/json`, which
/// `starlark-go` encodes strings with, escapes them for the same reason.
struct EscapeLineTerminators;

impl Formatter for EscapeLineTerminators {
    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        let mut rest = fragment;
        while let Some(i) = rest.find(['\u{2028}', '\u{2029}']) {
            let c = rest[i..]
                .chars()
                .next()
                .expect("`find` matched a char here");
            writer.write_all(rest[..i].as_bytes())?;
            writer.write_all(match c {
                '\u{2028}' => br"\u2028",
                _ => br"\u2029",
            })?;
            rest = &rest[i + c.len_utf8()..];
        }
        writer.write_all(rest.as_bytes())
    }
}

/// Serialize a value to a JSON string, escaping the characters JavaScript reads as line
/// terminators. Otherwise the same text as [`serde_json::to_string`].
pub(crate) fn to_json_string<T: ?Sized + Serialize>(value: &T) -> serde_json::Result<String> {
    let mut out = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, EscapeLineTerminators);
    value.serialize(&mut serializer)?;
    // `serde_json` writes UTF-8, and the escapes written above are ASCII.
    Ok(String::from_utf8(out).expect("JSON text is UTF-8"))
}
