//! Parser of the icon table and generator of `icons.rs`'s `Icon` enum.
//! `build.rs` runs it at build time; tests call it with broken input to check
//! that an unknown SVG element, a key without a path, and a malformed table
//! are errors, never panics.
//!
//! Supported SVG elements: `path`, `circle`, `ellipse`, `rect`; circles,
//! ellipses and rects are converted to path data on the 24x24 grid here so
//! that the runtime only deals with paths.

use std::fmt;

/// Why the icon table could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// `const P = {` is missing or the table has no entries.
    MissingObject,
    /// The object never closes.
    UnterminatedObject,
    /// A line of the table is not `key: '<svg>'`.
    BadEntry(String),
    /// A used SVG element the runtime has no conversion for.
    UnknownElement(String),
    /// An element lacks an attribute it cannot be drawn without.
    MissingAttribute { element: String, attr: String },
    /// A numeric attribute is not a number.
    BadNumber { attr: String, value: String },
    /// A key with an empty path.
    NoPath(String),
    /// An attribute the icon table does not support.
    UnknownAttribute { element: String, attr: String },
    /// `d` is empty or is not valid SVG path data.
    BadPath { element: String, value: String },
    /// An attribute value outside the supported set.
    BadAttributeValue {
        element: String,
        attr: String,
        value: String,
    },
    /// Text, a comment or a closing tag between the elements.
    StrayContent(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::MissingObject => write!(f, "no `const P = {{` table"),
            ParseError::UnterminatedObject => write!(f, "the `P` object never closes"),
            ParseError::BadEntry(line) => write!(f, "bad icon entry: {line}"),
            ParseError::UnknownElement(name) => write!(f, "unknown SVG element <{name}>"),
            ParseError::MissingAttribute { element, attr } => {
                write!(f, "<{element}> lacks the {attr} attribute")
            }
            ParseError::BadNumber { attr, value } => {
                write!(f, "{attr}=\"{value}\" is not a number")
            }
            ParseError::NoPath(key) => write!(f, "icon `{key}` has no path"),
            ParseError::UnknownAttribute { element, attr } => {
                write!(f, "<{element}> has an unknown attribute {attr}")
            }
            ParseError::BadPath { element, value } => {
                write!(f, "<{element}> has bad path data {value:?}")
            }
            ParseError::BadAttributeValue {
                element,
                attr,
                value,
            } => write!(
                f,
                "<{element}> has {attr}=\"{value}\", which is not supported"
            ),
            ParseError::StrayContent(content) => {
                write!(f, "unexpected content between the elements: {content:?}")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// One entry of `P`.
#[derive(Clone, Debug, PartialEq)]
pub struct IconDef {
    pub key: String,
    pub prims: Vec<Prim>,
}

/// One SVG element as path data: filled or stroked, with an opacity for the
/// stroke (`spin` draws its track at 0.28).
#[derive(Clone, Debug, PartialEq)]
pub struct Prim {
    pub d: String,
    pub fill: bool,
    /// 0..=255; 255 is opaque.
    pub opacity: u8,
}

/// Reads the `P` table of an icon definition file.
pub fn icons_table(source: &str) -> Result<Vec<IconDef>, ParseError> {
    const OPEN: &str = "const P = {";
    let start = source.find(OPEN).ok_or(ParseError::MissingObject)?;
    let rest = &source[start + OPEN.len()..];
    let end = rest.find("\n};").ok_or(ParseError::UnterminatedObject)?;
    let mut icons = Vec::new();
    for raw in rest[..end].lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| ParseError::BadEntry(line.to_string()))?;
        let key = key.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(ParseError::BadEntry(line.to_string()));
        }
        let mut value = value.trim();
        if let Some(v) = value.strip_suffix(',') {
            value = v.trim();
        }
        let value = value
            .strip_prefix('\'')
            .and_then(|v| v.strip_suffix('\''))
            .ok_or_else(|| ParseError::BadEntry(line.to_string()))?;
        let prims = elements(value)?;
        if prims.is_empty() {
            return Err(ParseError::NoPath(key.to_string()));
        }
        icons.push(IconDef {
            key: key.to_string(),
            prims,
        });
    }
    if icons.is_empty() {
        return Err(ParseError::MissingObject);
    }
    Ok(icons)
}

/// Turns the table into the Rust source included by `src/icons.rs`.
pub fn generate(source: &str) -> Result<String, ParseError> {
    let icons = icons_table(source)?;
    let mut out = String::new();
    out.push_str(
        "/// Vector icon generated from `src/icons/icons.txt`.\n\
         #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]\n\
         pub enum Icon {\n",
    );
    for icon in &icons {
        out.push_str("    ");
        out.push_str(&variant(&icon.key));
        out.push_str(",\n");
    }
    out.push_str("}\n\nimpl Icon {\n");
    out.push_str("    /// Every generated icon, in table order.\n    pub const ALL: [Icon; ");
    out.push_str(&icons.len().to_string());
    out.push_str("] = [\n");
    for icon in &icons {
        out.push_str("        Icon::");
        out.push_str(&variant(&icon.key));
        out.push_str(",\n");
    }
    out.push_str("    ];\n\n    /// The key in the icon table.\n    pub const fn key(self) -> &'static str {\n        match self {\n");
    for icon in &icons {
        out.push_str("            Icon::");
        out.push_str(&variant(&icon.key));
        out.push_str(" => ");
        out.push_str(&quote(&icon.key));
        out.push_str(",\n");
    }
    out.push_str(
        "        }\n    }\n\n    /// The SVG primitives of the key on the 24x24 grid.\n    \
         pub(crate) const fn primitives(self) -> &'static [Prim] {\n        match self {\n",
    );
    for icon in &icons {
        out.push_str("            Icon::");
        out.push_str(&variant(&icon.key));
        out.push_str(" => &[\n");
        for p in &icon.prims {
            out.push_str("                Prim { d: ");
            out.push_str(&quote(&p.d));
            out.push_str(", fill: ");
            out.push_str(if p.fill { "true" } else { "false" });
            out.push_str(", opacity: ");
            out.push_str(&p.opacity.to_string());
            out.push_str(" },\n");
        }
        out.push_str("            ],\n");
    }
    out.push_str("        }\n    }\n}\n");
    Ok(out)
}

fn variant(key: &str) -> String {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Parses the elements of one `P` value. Only a sequence of elements
/// separated by whitespace is supported: text, comments and closing tags
/// between them are errors.
fn elements(svg: &str) -> Result<Vec<Prim>, ParseError> {
    let bytes = svg.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] != b'<' || i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_alphabetic() {
            return Err(ParseError::StrayContent(svg[i..].to_string()));
        }
        let mut j = i + 1;
        let name_start = j;
        while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
            j += 1;
        }
        let name = &svg[name_start..j];
        if !matches!(name, "path" | "circle" | "ellipse" | "rect") {
            return Err(ParseError::UnknownElement(name.to_string()));
        }
        let mut attrs: Vec<(&str, &str)> = Vec::new();
        loop {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() {
                return Err(ParseError::BadEntry(format!("unterminated <{name}>")));
            }
            if bytes[j] == b'>' {
                j += 1;
                break;
            }
            if bytes[j] == b'/' {
                j += 1;
                if j < bytes.len() && bytes[j] == b'>' {
                    j += 1;
                    break;
                }
                continue;
            }
            let attr_start = j;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-' || bytes[j] == b'_')
            {
                j += 1;
            }
            let attr = &svg[attr_start..j];
            if attr.is_empty() {
                return Err(ParseError::BadEntry(format!("bad attribute in <{name}>")));
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= bytes.len() || (bytes[j] != b'"' && bytes[j] != b'\'') {
                    return Err(ParseError::BadEntry(format!("bad value in <{name}>")));
                }
                let quote = bytes[j];
                j += 1;
                let value_start = j;
                while j < bytes.len() && bytes[j] != quote {
                    j += 1;
                }
                if j >= bytes.len() {
                    return Err(ParseError::BadEntry(format!("unterminated <{name}>")));
                }
                attrs.push((attr, &svg[value_start..j]));
                j += 1;
            } else {
                attrs.push((attr, ""));
            }
        }
        out.push(prim(name, &attrs)?);
        i = j;
    }
    Ok(out)
}

fn prim(element: &str, attrs: &[(&str, &str)]) -> Result<Prim, ParseError> {
    const ALLOWED: &[&str] = &[
        "d",
        "cx",
        "cy",
        "r",
        "rx",
        "ry",
        "x",
        "y",
        "width",
        "height",
        "fill",
        "stroke",
        "stroke-opacity",
    ];
    for (name, _) in attrs {
        if !ALLOWED.contains(name) {
            return Err(ParseError::UnknownAttribute {
                element: element.to_string(),
                attr: name.to_string(),
            });
        }
    }
    let get = |name: &str| attrs.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
    let need = |name: &str| {
        get(name).ok_or_else(|| ParseError::MissingAttribute {
            element: element.to_string(),
            attr: name.to_string(),
        })
    };
    let number = |name: &str| -> Result<f32, ParseError> {
        let value = need(name)?;
        let number: f32 = value.parse().map_err(|_| ParseError::BadNumber {
            attr: name.to_string(),
            value: value.to_string(),
        })?;
        if !number.is_finite() {
            return Err(ParseError::BadNumber {
                attr: name.to_string(),
                value: value.to_string(),
            });
        }
        Ok(number)
    };
    let positive = |name: &str| -> Result<f32, ParseError> {
        let value = number(name)?;
        if value <= 0.0 {
            return Err(ParseError::BadAttributeValue {
                element: element.to_string(),
                attr: name.to_string(),
                value: value.to_string(),
            });
        }
        Ok(value)
    };
    let d = match element {
        "path" => {
            let d = need("d")?;
            if d.trim().is_empty() || zeno::validate_svg(d).is_err() {
                return Err(ParseError::BadPath {
                    element: element.to_string(),
                    value: d.to_string(),
                });
            }
            d.to_string()
        }
        "circle" => {
            let (cx, cy, r) = (number("cx")?, number("cy")?, positive("r")?);
            format!(
                "M {} {} a {},{} 0 1 0 {},0 a {},{} 0 1 0 {},0 Z",
                f(cx - r),
                f(cy),
                f(r),
                f(r),
                f(2.0 * r),
                f(r),
                f(r),
                f(-2.0 * r)
            )
        }
        "ellipse" => {
            let (cx, cy, rx, ry) = (
                number("cx")?,
                number("cy")?,
                positive("rx")?,
                positive("ry")?,
            );
            format!(
                "M {} {} a {},{} 0 1 0 {},0 a {},{} 0 1 0 {},0 Z",
                f(cx - rx),
                f(cy),
                f(rx),
                f(ry),
                f(2.0 * rx),
                f(rx),
                f(ry),
                f(-2.0 * rx)
            )
        }
        "rect" => {
            let (x, y, w, h) = (
                number("x")?,
                number("y")?,
                positive("width")?,
                positive("height")?,
            );
            let rx = match get("rx").or_else(|| get("ry")) {
                Some(v) => {
                    let value: f32 = v.parse().map_err(|_| ParseError::BadNumber {
                        attr: "rx".to_string(),
                        value: v.to_string(),
                    })?;
                    if !value.is_finite() || value < 0.0 {
                        return Err(ParseError::BadAttributeValue {
                            element: element.to_string(),
                            attr: "rx".to_string(),
                            value: v.to_string(),
                        });
                    }
                    value
                }
                None => 0.0,
            };
            rect_path(x, y, w, h, rx)
        }
        other => return Err(ParseError::UnknownElement(other.to_string())),
    };
    if let Some(value) = get("fill")
        && !matches!(value, "currentColor" | "color" | "none")
    {
        return Err(ParseError::BadAttributeValue {
            element: element.to_string(),
            attr: "fill".to_string(),
            value: value.to_string(),
        });
    }
    if let Some(value) = get("stroke")
        && value != "none"
    {
        return Err(ParseError::BadAttributeValue {
            element: element.to_string(),
            attr: "stroke".to_string(),
            value: value.to_string(),
        });
    }
    let fill = matches!(get("fill"), Some("currentColor" | "color"))
        && matches!(get("stroke"), Some("none"));
    let opacity = match get("stroke-opacity") {
        Some(v) => {
            let a: f32 = v.parse().map_err(|_| ParseError::BadNumber {
                attr: "stroke-opacity".to_string(),
                value: v.to_string(),
            })?;
            if !a.is_finite() {
                return Err(ParseError::BadNumber {
                    attr: "stroke-opacity".to_string(),
                    value: v.to_string(),
                });
            }
            (a.clamp(0.0, 1.0) * 255.0).round() as u8
        }
        None => 255,
    };
    Ok(Prim { d, fill, opacity })
}

fn rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> String {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    if r == 0.0 {
        return format!(
            "M {} {} H {} V {} H {} Z",
            f(x),
            f(y),
            f(x + w),
            f(y + h),
            f(x)
        );
    }
    format!(
        "M {} {} H {} A {},{} 0 0 1 {},{} V {} A {},{} 0 0 1 {},{} H {} A {},{} 0 0 1 {},{} V {} A {},{} 0 0 1 {},{} Z",
        f(x + r),
        f(y),
        f(x + w - r),
        f(r),
        f(r),
        f(x + w),
        f(y + r),
        f(y + h - r),
        f(r),
        f(r),
        f(x + w - r),
        f(y + h),
        f(x + r),
        f(r),
        f(r),
        f(x),
        f(y + h - r),
        f(y + r),
        f(r),
        f(r),
        f(x + r),
        f(y),
    )
}

/// Formats a coordinate without a trailing `.0` where it is an integer.
fn f(v: f32) -> String {
    if v == v.trunc() {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}
