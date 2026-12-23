/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use anyhow::Result;
    use lifeguard::module_parser::ParsedModule;
    use lifeguard::module_parser::read_and_parse_source;
    use lifeguard::pyrefly::module_name::ModuleName;
    use tempfile::NamedTempFile;

    fn parse(code: &[u8]) -> Result<ParsedModule> {
        let mut temp_file = NamedTempFile::with_suffix(".py")?;
        temp_file.write_all(code)?;
        temp_file.flush()?;

        let path = PathBuf::from(temp_file.path());
        let module_name = ModuleName::from_str("test");
        read_and_parse_source(&path, module_name, false)
    }

    fn check_string(code: &[u8], expected: &str) {
        let module = parse(code).unwrap();
        assert_eq!(module.first_syntax_error(), None);
        assert_eq!(module.ast.body.len(), 1);
        let assignment = module.ast.body[0].as_assign_stmt().unwrap();
        let value = assignment.value.as_string_literal_expr().unwrap();
        assert_eq!(value.value.to_str(), expected);
    }

    #[test]
    fn test_utf8_encoding() {
        let code: &[u8] = b"# -*- coding: utf-8 -*-\nx = \"hello world\"\n";
        check_string(code, "hello world");
    }

    #[test]
    fn test_utf8_with_unicode() {
        let code = "# -*- coding: utf-8 -*-\nx = \"hello 世界 🌍\"\n";
        check_string(code.as_bytes(), "hello 世界 🌍");
    }

    #[test]
    fn test_undecodable_sources_rejected() {
        let sources: [&[u8]; 7] = [
            b"# -*- coding: latin-1 -*-\nx = \"hello \xa6 world\"\n",
            // Lossy decoding drops the call.
            b"# -*- coding: latin-1 -*-\nimport os\ndef f(caf\xe9=os.chdir('/')):\n    pass\n",
            // Shift-JIS `\x83\x5c` ends in `\`, which hides the call in a string.
            b"# -*- coding: shift_jis -*-\nimport os\nx = \"\x83\x5c\"; os.chdir(\"/\") #\"\n",
            // Valid UTF-8, same trick.
            b"# -*- coding: shift_jis -*-\nimport os\nx = \"\xc2\x81\x5c\"; os.chdir(\"/\") #\"\n",
            // UTF-7 `+AAo-` is a newline.
            b"# coding: utf-7\nimport os\nx = 1 #+AAo-os.chdir('/')\n",
            // A lone `\r` ends line 1.
            b"\r# coding: shift_jis\nimport os\nx = \"\xc2\x81\x5c\"; os.chdir(\"/\") #\"\n",
            // `\r\n` ends one line.
            b"#!/usr/bin/env python\r\n# coding: shift_jis\r\nimport os\r\nx = \"\xc2\x81\x5c\"; os.chdir(\"/\") #\"\r\n",
        ];
        for code in sources {
            assert!(parse(code).is_err(), "{}", String::from_utf8_lossy(code));
        }
    }

    #[test]
    fn test_ascii_source_under_ascii_compatible_encoding() {
        for encoding in [
            "latin-1",
            "iso-latin-1",
            "ISO_8859_15",
            "cp1251",
            "koi8-r",
            "euc-jp",
            "gbk",
            "big5",
            "shift_jis",
        ] {
            let code = format!(
                "#!/usr/bin/env python\n# -*- coding: {encoding} -*-\nx = \"hello world\"\n"
            );
            check_string(code.as_bytes(), "hello world");
        }
    }

    #[test]
    fn test_encoding_cookies_outside_the_header_are_ignored() {
        for source in [
            "x = 'café'  # coding: utf-16\n",
            "x = 'café'\n# coding: utf-16\n",
            "# first comment\n# second comment\n# coding: utf-16\nx = 'café'\n",
        ] {
            check_string(source.as_bytes(), "café");
        }
    }

    #[test]
    fn test_encoding_cookie_after_blank_first_line_is_used() {
        let error = parse(b"\n# coding: utf-16\nx = 'hello'\n")
            .err()
            .expect("unsupported encoding on the second line should be rejected");
        assert!(format!("{error:#}").contains("unsupported source encoding `utf-16`"));
    }

    #[test]
    fn test_utf8_aliases_and_bom() {
        check_string(
            "# coding: utf8\nx = \"caf\u{e9}\"\n".as_bytes(),
            "caf\u{e9}",
        );
        check_string(b"\xef\xbb\xbf# coding: utf-8\nx = \"a\"\n", "a");
        check_string(b"\xef\xbb\xbfx = \"a\"\n", "a");
    }

    #[test]
    fn test_ascii_source_under_stateful_or_wide_encoding_rejected() {
        let sources: [&[u8]; 8] = [
            // `~{` switches to GB2312.
            b"# coding: hz\nimport os\nx = 1 #~{~}\n",
            // `\\` is a yen sign.
            b"# coding: shift_jis_2004\nx = \"\\\\\"\n",
            // A cookie after a BOM must be `utf-8` ...
            b"\xef\xbb\xbf# coding: latin-1\nx = 1\n",
            // ... exactly.
            b"\xef\xbb\xbf# coding: utf8\nx = 1\n",
            // `ESC $ B` switches to JIS X 0208.
            b"# coding: iso-2022-jp\nimport os\nx = 1 #\x1b$B\n",
            b"# coding: utf-16\nx = 1\n",
            // EBCDIC.
            b"# coding: cp037\nx = 1\n",
            // `xn--` labels decode as Punycode.
            b"# coding: idna\nimport xn--ls8h\n",
        ];
        for code in sources {
            assert!(parse(code).is_err(), "{}", String::from_utf8_lossy(code));
        }
    }

    /// A name resolves as `encodings.search_function` resolves it, so an alias spelled with
    /// `.` finds the same codec, and a codec the standard library lacks is not trusted.
    #[test]
    fn test_ascii_source_under_unresolved_or_dotted_alias_rejected() {
        let sources: [&[u8]; 7] = [
            // `unicode_1_1_utf_7` once `.` reads as `_`.
            b"# coding: unicode.1.1.utf.7\nimport os\nx = 1 #+AAo-os.chdir('/')\n",
            b"# coding: iso.2022.jp\nx = 1\n",
            b"# coding: utf.16be\nx = 1\n",
            // CPython raises SyntaxError; a codec registered at runtime may rewrite the source.
            b"# coding: utf8x\nx = 1\n",
            b"# coding: pyxl\nx = 1\n",
            // A dotted name that is no alias names no module either.
            b"# coding: cp.1251\nx = 1\n",
            b"# coding: UTF.8\nx = 1\n",
        ];
        for code in sources {
            assert!(parse(code).is_err(), "{}", String::from_utf8_lossy(code));
        }
    }

    #[test]
    fn test_ascii_source_under_dotted_alias_of_transparent_codec() {
        for encoding in ["ansi.x3.4.1968", "iso.ir.6", "ms.kanji"] {
            let code = format!("# coding: {encoding}\nx = \"hello world\"\n");
            check_string(code.as_bytes(), "hello world");
        }
    }

    #[test]
    fn test_utf8_syntax_error_rejected() {
        let code = "# -*- coding: cp1252 -*-\nx = �hello�\n";
        assert!(parse(code.as_bytes()).is_err());
    }
}
