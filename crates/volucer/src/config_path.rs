//! Config-file location and the `-o KEY=VALUE` override grammar.
//
//! The override parser is here rather than in `volucer-core` because it is a *front-end*
//! concern: it describes how a command line amends a file, which is a question only the
//! binary has. Everything downstream of it works on the `toml::Table` this produces.
//
//! Keys are not a special case of the file's grammar. A pair is parsed as a *value* with the
//! file's own parser (see [`literal`]), so `-o server.http=127.0.0.1:8080` and the same line
//! written in the file produce the same type — no per-key table here can disagree with the
//! file's own typing.

use crate::*;

pub(crate) const DEFAULT_CONFIG_NAMES: [&str; 2] = ["volucer.toml", ".volucer.toml"];

/// The environment variable that names a configuration file explicitly.
pub(crate) const ENV_CONFIG: &str = "VOLUCER_CONFIG";

/// How a configuration file is chosen, for every subcommand — one rule rather than four.
///
/// Four sources, in this order:
///
/// 1. **The file named on the command line.** `-c` wins over everything, so an explicit path always
///    means what it says.
/// 2. **The subcommand's own variable** (`VOLUCER_HEALTH_CONFIG`, `VOLUCER_STATUS_CONFIG`), which a
///    container can set to point a probe at a file a `CMD` was not given.
/// 3. **[`ENV_CONFIG`]**, which is what an image with a fixed `CMD` can actually override.
/// 4. **The default names that exist** in the working directory, in
///    [`DEFAULT_CONFIG_NAMES`] order.
///
/// `None` means nothing named a file at all — which is not the same as "nothing to do": `serve` and
/// `check` treat it as a fileless deployment, while the probes substitute
/// [`DEFAULT_CONFIG_NAMES`]`[0]` so a missing file **fails** them rather than leaving them with
/// nothing to probe. The lookup is a parameter so a test can answer for the environment instead of
/// writing it, which is global and would race every other test in the binary — the same reason
/// [`volucer_core::env::expand_with`] takes one.
pub(crate) fn resolve_config_path(
    named: Option<PathBuf>,
    own: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    named
        .or_else(|| own.and_then(|name| named_by(lookup, name)))
        .or_else(|| named_by(lookup, ENV_CONFIG))
        .or_else(|| first_existing(Path::new(""), &DEFAULT_CONFIG_NAMES))
}

/// A variable, when it names a file rather than holding nothing.
///
/// An empty value is treated as unset rather than as the path `""`, which would fail to read with a
/// message about a directory that is not one. `serve`'s `VOLUCER_CONFIG=""` is therefore the same
/// statement as leaving it out, which is what a shell variable interpolated from nothing should
/// mean.
pub(crate) fn named_by(lookup: &dyn Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    lookup(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The first of `names` that exists in `dir`, in the order given.
///
/// The directory is a parameter so that the precedence rule — and nothing else — is what a test
/// checks, without either writing the process's working directory (global, and a race against
/// every other test in the binary) or depending on what happens to sit in the crate root.
pub(crate) fn first_existing(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names
        .iter()
        .map(|name| dir.join(name))
        .find(|candidate| candidate.exists())
}

/// One override's text as a TOML value.
///
/// **Parsed as a value, not as a document.** `str::parse::<toml::Value>` reads a whole
/// configuration, so `8` and `127.0.0.1:8080` both fail there and a caller that fell back to a
/// string would make every override a string — including `workers=8`, which then fails the type
/// check with a message about the *value* rather than about the number it was. The wrapping below
/// is what asks the grammar the value question, so quoting, integers, floats, booleans, arrays and
/// datetimes all behave exactly as they do in the file.
///
/// A value that still does not parse is a **string**, which is the answer a listener needs:
/// `127.0.0.1:8080` and `unix:/run/app.sock` are not TOML and are the two most common things to
/// pass.
pub(crate) fn literal(text: &str) -> toml::Value {
    format!("value = {text}")
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut table| table.remove("value"))
        .unwrap_or_else(|| toml::Value::String(text.to_string()))
}

/// Split a `KEY=VALUE` pair at the first `=` that is **not inside a quoted key**.
///
/// `split_once('=')` is nearly right, but quoting is what lets a map key hold a dot
/// (`server.env."APP.NAME"`), and a key that may hold a dot may hold an `=` too. Scanning with the
/// quote state means the value keeps every `=` it has, which is also what a query string in a
/// value needs.
pub(crate) fn split_pair(pair: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in pair.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '=' if !quoted => return Some((&pair[..index], &pair[index + 1..])),
            _ => {}
        }
    }
    None
}

/// Split a dotted key into segments, accepting `name[N]` and `"quoted name"` on the way.
///
/// Quoting is TOML's own, and it is what makes the two things a plain dot-split cannot express
/// possible: a map key that contains a dot (`server.env."APP.NAME"=x`) and a key that only looks
/// like an index (`server.env."routes[0]"=x`). Inside a quoted key every character is literal, so
/// the two syntaxes cannot be mistaken for one another.
pub(crate) fn key_segments(key: &str) -> Result<Vec<KeySegment>, ServerError> {
    let problem = |reason: &str| {
        invalid_override(format!(
            "--override {key:?} {reason}; a dotted key is `section.key`, an element of an array of \
             tables is `section.array[0].key`, and a key that itself holds a dot is \
             `section.\"quoted.key\"`"
        ))
    };

    let chars: Vec<char> = key.chars().collect();
    let mut segments = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '"' {
            let (name, next) = quoted_key(&chars, i).ok_or_else(|| {
                problem("has a quoted key that is unterminated (`\\\"` and `\\\\` are the escapes)")
            })?;
            segments.push(KeySegment::Key(name));
            i = next;
        } else if chars[i] == '[' {
            let (index, next) = index_segment(&chars, i)
                .ok_or_else(|| problem("has a bracket that is not an index; write `[0]`"))?;
            segments.push(KeySegment::Index(index));
            i = next;
        } else {
            let start = i;
            while i < chars.len() && chars[i] != '.' && chars[i] != '[' {
                i += 1;
            }
            if start == i {
                return Err(problem("has an empty segment"));
            }
            let segment: String = chars[start..i].iter().collect();
            if segment.contains('"') {
                return Err(problem(
                    "has a quote inside an unquoted key; quote the whole key",
                ));
            }
            // A `]` here is an index that lost its `[`, which is a typo worth naming rather than
            // turning into a table key called `http]`.
            if segment.contains(']') {
                return Err(problem(
                    "has a `]` without a matching `[`; an index is written `[0]`",
                ));
            }
            segments.push(KeySegment::Key(segment));
            // `routes[0]` is one key in PHP and two segments here, and either way no dot sits
            // between the name and the bracket, so the bracket is allowed to abut the name.
            if i < chars.len() && chars[i] == '[' {
                continue;
            }
        }

        if i == chars.len() {
            break;
        }
        if chars[i] != '.' {
            return Err(problem(
                "has something after a segment that is neither `.` nor `[`",
            ));
        }
        i += 1;
        if i == chars.len() {
            return Err(problem("ends with a dot"));
        }
    }
    Ok(segments)
}

/// Read `[N]` starting at `chars[open]`, returning the index and the position after the `]`.
///
/// `[01]` is accepted as `1`; a negative or empty index is not, because neither names an element
/// of an array that has a length.
pub(crate) fn index_segment(chars: &[char], open: usize) -> Option<(usize, usize)> {
    let mut index = 0usize;
    let mut i = open + 1;
    let start = i;
    while i < chars.len() {
        let Some(digit) = chars[i].to_digit(10) else {
            break;
        };
        index = index.checked_mul(10)?.checked_add(digit as usize)?;
        i += 1;
    }
    if i == start || chars.get(i) != Some(&']') {
        return None;
    }
    Some((index, i + 1))
}

/// Read a `"quoted key"` starting at `chars[open]`, returning the key and the position after it.
pub(crate) fn quoted_key(chars: &[char], open: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut i = open + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                i += 1;
                match *chars.get(i)? {
                    '"' => name.push('"'),
                    '\\' => name.push('\\'),
                    _ => return None,
                }
                i += 1;
            }
            '"' => return Some((name, i + 1)),
            other => {
                name.push(other);
                i += 1;
            }
        }
    }
    None
}

/// Whether raw text opens like a TOML array or table.
pub(crate) fn opens_structured(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with('[') || text.starts_with('{')
}

/// Lay one `KEY=VALUE` pair onto the table.
///
/// The value is read by [`literal`], which is what gives `-o backends.app.workers=8` an integer and
/// `-o server.http=127.0.0.1:8080` the string it looks like — no per-key knowledge here, and no way
/// for this function to disagree with the file's own typing.
pub(crate) fn apply_override(table: &mut toml::Table, pair: &str) -> Result<(), ServerError> {
    let (key, raw) = split_pair(pair).ok_or_else(|| {
        invalid_override(format!(
            "--override {pair:?} is not KEY=VALUE; write -o server.http=127.0.0.1:8080 \
             (quote the whole pair in a shell)"
        ))
    })?;
    let key = key.trim();
    if key.is_empty() {
        return Err(invalid_override(format!(
            "--override {pair:?} names no key; write it as KEY=VALUE"
        )));
    }
    // An include is a statement about *files*, and by the time a pair is laid on the table the
    // files have already been read. Accepting the pair would leave a key in the table that
    // `Config` has no field for, so `-o include=base.toml` would be refused with "unknown field
    // `include`" — a message about a key that exists in every other file. Refused here, by name,
    // with the answer: the include belongs in the file.
    //
    // `include_dir` is refused with the same words rather than a second message about a second
    // spelling: on the command line both are one mistake, and the file is the answer to both.
    if key == "include" || key == "include_dir" || key.starts_with("include.") {
        return Err(invalid_override(format!(
            "--override {key} cannot add an include: the files are read before the overrides are \
             applied, so the key would describe files nothing read. Write it in the configuration \
             file instead"
        )));
    }

    // Expanded before it is parsed, so `${PORT:-8080}` works in a listener position exactly as it
    // does in the file — where the substitution is on the *text* for the same reason.
    let expanded = volucer_core::env::expand(raw.trim())
        .map_err(|reason| invalid_override(format!("--override {key}: {reason}")))?;
    let value = literal(&expanded);

    // `literal` answers "a string" for anything it cannot parse, which is right for a listener and
    // wrong for an array: `['a' => 'b']` — PHP, or JSON with `:` — would become a *string* and be
    // refused later for being the wrong type, a message that names neither the real mistake nor
    // the file format. Only a value that opens like TOML and did not parse is caught here, so a
    // quoted `"[time]"` is still an ordinary string.
    if opens_structured(&expanded) && matches!(value, toml::Value::String(_)) {
        return Err(invalid_override(format!(
            "--override {key}: {} is not a TOML array or table; PHP and JSON syntax are not read \
             here, so write TOML inline syntax — `[{{ key = \"value\" }}]` for an array of tables — \
             or quote the value to force a string",
            expanded.trim()
        )));
    }

    place(table, &key_segments(key)?, value, key)
}

/// Walk `segments` from `cursor`, inserting `value` at the end.
///
/// A table or an array is created only where a segment needs one, so `-o server.http=…` never
/// grows an empty `routes` array. An existing container of the *wrong* shape is refused rather
/// than replaced, because both `-o server.routes[0].backend=…` and `-o server.routes=[…]` are
/// writable and replacing would make the result depend on the order the pairs were written in —
/// a precedence an operator cannot see in the file they are reasoning about.
pub(crate) fn place(
    cursor: &mut toml::Table,
    segments: &[KeySegment],
    value: toml::Value,
    key: &str,
) -> Result<(), ServerError> {
    let Some((head, rest)) = segments.split_first() else {
        return Err(invalid_override(format!(
            "--override {key:?} names no key; write it as KEY=VALUE"
        )));
    };
    let KeySegment::Key(name) = head else {
        return Err(invalid_override(format!(
            "--override {key:?} indexes a value that is not there; an index needs an array to \
             index, so write `section.array[0]`"
        )));
    };
    if rest.is_empty() {
        cursor.insert(name.clone(), value);
        return Ok(());
    }

    let wants_array = matches!(rest[0], KeySegment::Index(_));
    let entry = cursor.entry(name.clone()).or_insert_with(|| {
        if wants_array {
            toml::Value::Array(Vec::new())
        } else {
            toml::Value::Table(toml::Table::new())
        }
    });
    match entry {
        toml::Value::Table(table) if !wants_array => place(table, rest, value, key),
        toml::Value::Array(items) if wants_array => place_in_array(items, rest, value, key),
        other => {
            let hint = if wants_array {
                format!("it is not an array, so write `{name}.key` or replace it with `{name}=[…]`")
            } else {
                format!("it is not a table, so write `{name}[0].key`")
            };
            Err(invalid_override(format!(
                "--override {key:?} passes through {name:?}, which already holds a {}; {hint}",
                other.type_str()
            )))
        }
    }
}

/// Take `segments` (which begin with an index) inside `items` and insert `value` where they end.
///
/// An index may name an existing element or **one past the end**, which appends and is the only
/// way to add an entry without writing the whole array — the reason this syntax exists. Anything
/// further is refused rather than padded: an element invented in the middle would be a route or a
/// backend that nobody wrote and that no default can guess.
pub(crate) fn place_in_array(
    items: &mut Vec<toml::Value>,
    segments: &[KeySegment],
    value: toml::Value,
    key: &str,
) -> Result<(), ServerError> {
    let Some((head, rest)) = segments.split_first() else {
        return Err(invalid_override(format!(
            "--override {key:?} names no key; write it as KEY=VALUE"
        )));
    };
    let KeySegment::Index(index) = *head else {
        return Err(invalid_override(format!(
            "--override {key:?} names an array but no element; write `[…]` or `[0]`"
        )));
    };
    if index > items.len() {
        return Err(invalid_override(format!(
            "--override {key:?} names element {index} of an array that holds {}; an index may add \
             one element at the end, not leave a gap",
            items.len()
        )));
    }
    if index == items.len() {
        if rest.is_empty() {
            items.push(value);
            return Ok(());
        }
        items.push(toml::Value::Table(toml::Table::new()));
    }
    if rest.is_empty() {
        items[index] = value;
        return Ok(());
    }
    match &mut items[index] {
        toml::Value::Table(table) => place(table, rest, value, key),
        other => Err(invalid_override(format!(
            "--override {key:?} passes through element {index}, which already holds a {}; name a \
             key inside it, or replace the element with `[{index}]=…`",
            other.type_str()
        ))),
    }
}

/// One `-o` pair that cannot be applied.
///
/// `volucer_core::Error::Config` rather than a new variant: a bad override *is* a configuration
/// error, and it reaches the operator through the same `configuration error: …` line as a bad file.
pub(crate) fn invalid_override(reason: String) -> ServerError {
    ServerError::from(volucer_core::Error::Config(reason))
}

/// One `KEY=VALUE` pair whose value is forced to be a TOML **string**.
///
/// Quoted rather than passed to [`literal`]: a listener may be `unix:/run/app.sock`, which no TOML
/// grammar accepts unquoted, and a bare `8080` would otherwise be read as a number and refused by
/// the type check. A `default_missing_value = "8080"` on a string-typed key is exactly that trap.
/// Backslashes and quotes are escaped, so a Windows path survives as one value.
pub(crate) fn string_pair(key: &str, value: &str) -> String {
    format!(
        "{key}=\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

/// One `KEY=<N>` pair whose value is a TOML **integer**.
///
/// A number, not a string: [`literal`] reads it as TOML, which is what makes the type check accept
/// it without a per-key rule.
pub(crate) fn count_pair(key: &str, count: u32) -> String {
    format!("{key}={count}")
}

/// The front controller `--fcgi` implies, when the operator named none.
///
/// A WSGI or Rack program is not `index.php`: leaving the PHP-shaped default in place means every
/// path naming no file resolves to `index.php`, which does not exist, and answers 404. So `--fcgi`
/// means "serve only real files" unless told otherwise — the same meaning `--front-controller ''`
/// has.
///
/// **It is returned as a flag rather than written as a configuration key**, and that is not
/// cosmetic: `Config::validate` refuses an empty `server.front_controller` in the table, because
/// TOML cannot tell `front_controller = ""` from an absent key and the meaning is reserved for the
/// flag. Returning it here puts it on the same path an explicit `--front-controller` takes, so the
/// reserved spelling has exactly one implementation.
pub(crate) fn implied_front_controller(backend: &Backends) -> Option<&'static str> {
    matches!(backend, Backends::Fcgi(_)).then_some("")
}
