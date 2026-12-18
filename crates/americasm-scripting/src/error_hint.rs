//! Readable script errors: where an error happened (file and line) and a short hint on the
//! usual cause, for the server console, the web panel log and the client F8 console.
//!
//! Works on the plain error text each runtime already produces:
//! - Lua: chunks are named `@<resource>/<path>`, so errors read `<resource>/<path>:12: msg`
//!   (or `[string "<path>"]:12: msg` for code loaded from a string).
//! - JavaScript: `syntax error in '<path>': line 12: msg`.
//! - C#: `.NET` stack frames, `at Type.Method() in C:\src\File.cs:line 12`.

/// Where an error happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorLocation {
    /// Script path as the runtime names it (usually `<resource>/<path>` or `<path>`).
    pub file: String,
    pub line: u32,
}

/// Finds the first `file:line` in an error message, or `None` when it carries none.
pub fn locate(message: &str) -> Option<ErrorLocation> {
    locate_js(message)
        .or_else(|| locate_cs(message))
        .or_else(|| locate_lua(message))
}

fn parse_line(digits: &str) -> Option<u32> {
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse().ok().filter(|n| *n > 0)
}

/// `syntax error in 'client/main.js': line 12: ...`
fn locate_js(message: &str) -> Option<ErrorLocation> {
    let start = message.find(" in '")? + 5;
    let rest = &message[start..];
    let end = rest.find('\'')?;
    let file = &rest[..end];
    let after = rest[end + 1..].strip_prefix(": line ")?;
    Some(ErrorLocation {
        file: file.to_owned(),
        line: parse_line(after)?,
    })
}

/// `at Foo.Bar() in C:\src\Main.cs:line 12`
fn locate_cs(message: &str) -> Option<ErrorLocation> {
    let idx = message.find(":line ")?;
    let line = parse_line(&message[idx + 6..])?;
    let before = &message[..idx];
    let start = before.rfind(" in ").map(|i| i + 4)?;
    let path = &before[start..];
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    (!file.is_empty()).then(|| ErrorLocation {
        file: file.to_owned(),
        line,
    })
}

/// `res/client/main.lua:12: ...` or `[string "main.lua"]:12: ...`
fn locate_lua(message: &str) -> Option<ErrorLocation> {
    if let Some(start) = message.find("[string \"") {
        let rest = &message[start + 9..];
        let end = rest.find("\"]:")?;
        return Some(ErrorLocation {
            file: rest[..end].to_owned(),
            line: parse_line(&rest[end + 3..])?,
        });
    }
    let mut search = 0;
    while let Some(rel) = message[search..].find(".lua:") {
        let colon = search + rel + 4;
        let file_start = message[..colon]
            .rfind(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '(' | '@'))
            .map_or(0, |i| i + 1);
        if let Some(line) = parse_line(&message[colon + 1..]) {
            return Some(ErrorLocation {
                file: message[file_start..colon].to_owned(),
                line,
            });
        }
        search = colon + 1;
    }
    None
}

/// A short hint for the most common script mistakes, or `None` when nothing fits.
pub fn hint(message: &str) -> Option<&'static str> {
    let m = message;
    let has = |needle: &str| m.contains(needle);
    Some(if has("attempt to call a nil value") || has("is not a function") {
        "this function does not exist here. Check the spelling, that it is defined before it is called, and that it runs on the right side (client or server). FiveM natives are listed in docs/MIGRATING_FROM_FIVEM.md"
    } else if has("attempt to index a nil value")
        || has("Cannot read properties of undefined")
        || has("Cannot read properties of null")
        || has("NullReferenceException")
    {
        "a value used here is nil. Check that it exists first (if x then ... end), for example a player that left or an export whose resource is not started"
    } else if has("attempt to perform arithmetic on a nil value")
        || has("attempt to perform arithmetic on a string value")
    {
        "math on a missing or text value. Use tonumber(x) and check it is not nil"
    } else if has("attempt to concatenate a nil value") || has("attempt to concatenate a table value")
    {
        "joining text with a nil or table value. Wrap it in tostring(x)"
    } else if has("attempt to compare") {
        "comparing values of different types (for example a number and nil). Check both sides"
    } else if has("bad argument") {
        "a function got the wrong type or number of arguments. Check the call against docs/AMERICASM_LUA_API.md"
    } else if has("is not defined") || has("ReferenceError") {
        "this name is not defined. Check the spelling, or declare it with let or const"
    } else if has("stack overflow") {
        "a function keeps calling itself. Check for recursion without an end condition"
    } else if has("'end' expected")
        || has("unexpected symbol")
        || has("syntax error")
        || has("'=' expected")
        || has("unfinished string")
        || has("expected ")
    {
        "the file does not parse. Look at the line shown and the one before it for a missing end, bracket or quote"
    } else if has("watchdog") {
        "the script ran too long in one go. Split long loops with Wait(0) or move work into a thread"
    } else if has("permission denied") || has("capability") {
        "the resource is missing a capability. Add it under [capabilities] in resource.toml (see docs/SERVER_ADMIN_GUIDE.md)"
    } else if has("export '") && has("not found") {
        "the export does not exist or its resource is not started. Check the name and start order (ensure the other resource first)"
    } else if has("KeyNotFoundException") {
        "a dictionary key is missing. Use TryGetValue"
    } else if has("InvalidCastException") {
        "a value has another type than expected. Script values arrive as long, double, string, bool, List or Dictionary"
    } else {
        return None;
    })
}

/// The name in `... nil value (global 'Name')` / `(field 'Name')` / `(method 'Name')`.
fn nil_name<'a>(message: &'a str, what: &str) -> Option<&'a str> {
    let at = message.find(what)?;
    let rest = &message[at + what.len()..];
    let open = rest.find(" '")?;
    if !rest[..open].trim_start().starts_with('(') {
        return None;
    }
    let tail = &rest[open + 2..];
    let close = tail.find('\'')?;
    let name = &tail[..close];
    (!name.is_empty() && name.len() <= 64).then_some(name)
}

/// Levenshtein distance, capped: returns `cap + 1` as soon as it is larger.
fn edit_distance(a: &str, b: &str, cap: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > cap {
        return cap + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        let mut row_min = cur[0];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(!ca.eq_ignore_ascii_case(cb));
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
            row_min = row_min.min(cur[j + 1]);
        }
        if row_min > cap {
            return cap + 1;
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The documented API name closest to `name` (same name in other case, or up to two edits).
pub fn did_you_mean(name: &str) -> Option<&'static str> {
    if name.len() < 4 {
        return None;
    }
    let mut best: Option<(usize, &'static str)> = None;
    for entry in crate::docs::BUILTIN_API_DOCS {
        let cand = entry.name;
        if cand == name || !cand.starts_with(|c: char| c.is_ascii_uppercase()) {
            continue;
        }
        let d = if cand.eq_ignore_ascii_case(name) {
            0
        } else {
            edit_distance(name, cand, 2)
        };
        if d <= 2 && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, cand));
        }
    }
    best.map(|(_, c)| c)
}

/// A hint that names the fix for this exact error, when one is known.
pub fn specific_hint(message: &str) -> Option<String> {
    if let Some(name) = nil_name(message, "attempt to index a nil value") {
        let fix = match name {
            "ESX" | "QBCore" | "QBX" | "qbx" => {
                "start americasm-compat-framework and import @americasm-compat-framework/shared/framework.lua (americasm-cli import-fivem adds it for ESX, QBCore and Qbox scripts)"
            }
            "lib" | "cache" => {
                "add \"@americasm-lib/init.lua\" under [imports] shared in resource.toml (ox_lib imports are mapped to it by import-fivem)"
            }
            "MySQL" => {
                "start americasm-mysql and import @americasm-mysql/lib/MySQL.lua (import-fivem adds it)"
            }
            _ => return None,
        };
        return Some(format!("'{name}' is not loaded in this resource: {fix}"));
    }
    let name = nil_name(message, "attempt to call a nil value")?;
    if let Some(close) = did_you_mean(name) {
        if close.eq_ignore_ascii_case(name) {
            return Some(format!("names are case-sensitive: did you mean {close}?"));
        }
        return Some(format!("did you mean {close}?"));
    }
    let fivem_like = name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    fivem_like.then(|| {
        format!(
            "{name} is not available here. If it is a FiveM native, see docs/FIVEM_READINESS.md: resources converted with americasm-cli import-fivem get the FiveM layer, and some natives are not available yet"
        )
    })
}

/// The message with its location and hint added: `msg (at file:line). Hint: ...`.
/// Messages that already carry the note are returned unchanged.
pub fn explain(message: &str) -> String {
    if message.contains(" Hint: ") {
        return message.to_owned();
    }
    let mut out = message.to_owned();
    if let Some(loc) = locate(message) {
        let at = format!("{}:{}", loc.file, loc.line);
        // Lua already starts with it; C# and JS bury it in a stack frame or another form.
        if !message.lines().next().unwrap_or_default().contains(&at) {
            out.push_str(&format!(" (at {at})"));
        }
    }
    if let Some(h) = specific_hint(message) {
        out.push_str(". Hint: ");
        out.push_str(&h);
    } else if let Some(h) = hint(message) {
        out.push_str(". Hint: ");
        out.push_str(h);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(file: &str, line: u32) -> Option<ErrorLocation> {
        Some(ErrorLocation {
            file: file.to_owned(),
            line,
        })
    }

    #[test]
    fn finds_lua_chunk_locations() {
        assert_eq!(
            locate("runtime error: garage/client/main.lua:42: attempt to index a nil value (local 'veh')"),
            loc("garage/client/main.lua", 42)
        );
        assert_eq!(
            locate("[string \"server.lua\"]:7: 'end' expected near <eof>"),
            loc("server.lua", 7)
        );
        assert_eq!(
            locate("callback error: bad\nstack traceback:\n\t[C]: in ?\n\tshop/s.lua:3: in function <shop/s.lua:1>"),
            loc("shop/s.lua", 3)
        );
    }

    #[test]
    fn finds_js_and_cs_locations() {
        assert_eq!(
            locate("syntax error in 'client/main.js': line 12: expected Semicolon, got Ident(\"x\")"),
            loc("client/main.js", 12)
        );
        assert_eq!(
            locate("NullReferenceException: Object reference not set\n   at Shop.Main.OnBuy(Int64 src) in C:\\src\\Shop\\Main.cs:line 31"),
            loc("Main.cs", 31)
        );
    }

    #[test]
    fn no_location_without_a_line() {
        assert_eq!(locate("export 'a:b' not found"), None);
        assert_eq!(locate("res/x.lua: no such file"), None);
    }

    #[test]
    fn explains_common_mistakes() {
        let out = explain("garage/c.lua:5: attempt to call a nil value (global 'GetPlayerPedd')");
        assert!(!out.contains("(at "), "location already leads the message: {out}");
        let cs = explain("NullReferenceException: x\n   at A.B() in C:\\s\\Main.cs:line 9");
        assert!(cs.contains("(at Main.cs:9)"), "{cs}");
        assert!(out.contains("Hint: GetPlayerPedd is not available here"), "{out}");
        assert!(explain("x").eq("x"));
        assert_eq!(explain(&out), out, "explaining twice must not repeat the note");
        assert!(hint("TypeError: Cannot read properties of undefined (reading 'x')").is_some());
        assert!(hint("InvalidCastException: Unable to cast").is_some());
    }

    #[test]
    fn names_the_fix_for_missing_functions_and_objects() {
        let typo = explain("shop/c.lua:5: attempt to call a nil value (global 'GetPlayerCoord')");
        assert!(typo.contains("did you mean GetPlayerCoords?"), "{typo}");
        let case = explain("shop/c.lua:5: attempt to call a nil value (global 'getplayercoords')");
        assert!(case.contains("case-sensitive: did you mean GetPlayerCoords?"), "{case}");
        let fivem = explain("shop/c.lua:5: attempt to call a nil value (global 'CreateCam')");
        assert!(fivem.contains("CreateCam is not available here") && fivem.contains("FIVEM_READINESS"), "{fivem}");
        let esx = explain("shop/s.lua:1: attempt to index a nil value (global 'ESX')");
        assert!(esx.contains("americasm-compat-framework"), "{esx}");
        let local = explain("shop/s.lua:1: attempt to call a nil value (local 'cb')");
        assert!(local.contains("Hint: this function does not exist"), "{local}");
        let lower = explain("shop/s.lua:1: attempt to call a nil value (global 'helper')");
        assert!(lower.contains("Hint: this function does not exist"), "{lower}");
        assert_eq!(did_you_mean("Wat"), None);
        assert_eq!(edit_distance("kitten", "sitting", 5), 3);
    }
}
