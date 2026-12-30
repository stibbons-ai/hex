use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::marker::PhantomData;
use std::path::Path;

use serde::{Deserialize, Deserializer, de};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Labels {
    #[serde(deserialize_with = "object_list")]
    intakes: Vec<ExpectedIntake>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedIntake {
    pub file: String,
    #[serde(default, rename = "description")]
    _description: String,
    #[serde(deserialize_with = "object_list")]
    pub documents: Vec<ExpectedDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ExpectedDocument {
    pub file_name: String,
    #[serde(rename = "documentDate", deserialize_with = "document_date")]
    _document_date: (),
}

struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

fn object_list<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    Vec::<Object<T>>::deserialize(deserializer)
        .map(|objects| objects.into_iter().map(|Object(value)| value).collect())
}

fn document_date<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    let Some(date) = Option::<String>::deserialize(deserializer)? else {
        return Ok(());
    };
    if is_calendar_date(&date) {
        Ok(())
    } else {
        Err(de::Error::custom(
            "expected a real calendar date YYYY-MM-DD or null",
        ))
    }
}

fn is_calendar_date(date: &str) -> bool {
    let Ok(bytes) = <&[u8; 10]>::try_from(date.as_bytes()) else {
        return false;
    };
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4]
            .iter()
            .chain(&bytes[5..7])
            .chain(&bytes[8..])
            .all(u8::is_ascii_digit)
    {
        return false;
    }
    let year: u32 = date[..4].parse().expect("four ASCII digits");
    let month: u32 = date[5..7].parse().expect("two ASCII digits");
    let day: u32 = date[8..].parse().expect("two ASCII digits");
    let days = match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return false,
    };
    year != 0 && (1..=days).contains(&day)
}

fn is_eml(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .last_chunk::<4>()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(b".eml"))
}

pub fn load(folder: &Path) -> Result<Vec<ExpectedIntake>, String> {
    let path = folder.join("expected.json");
    load_set(folder, &path).map_err(|why| format!("{path:?}: {why}"))
}

fn load_set(folder: &Path, path: &Path) -> Result<Vec<ExpectedIntake>, String> {
    let io_message = |error: io::Error| error.to_string();
    if !path.symlink_metadata().map_err(io_message)?.is_file() {
        return Err("not a regular file".into());
    }
    let bytes = fs::read(path).map_err(io_message)?;
    let Object(Labels { intakes }) = serde_json::from_slice(&bytes).map_err(|error| {
        let reason = if error.is_data() {
            "invalid labels data"
        } else {
            "invalid labels JSON"
        };
        format!(
            "{reason} at line {} column {}",
            error.line(),
            error.column()
        )
    })?;
    let mut files = HashSet::new();
    for (index, intake) in intakes.iter().enumerate() {
        let intake_number = index + 1;
        let file = &intake.file;
        if file.len() <= 4 || !is_eml(file.as_ref()) || file.contains(['/', '\\', '\0']) {
            return Err(format!(
                "Intake {intake_number}: file is not a plain .eml file name"
            ));
        }
        if !files.insert(OsStr::new(file)) {
            return Err(format!("Intake {intake_number}: duplicate file"));
        }
        let mut names = HashSet::new();
        for (index, document) in intake.documents.iter().enumerate() {
            let document_number = index + 1;
            let name = &document.file_name;
            if name.is_empty() {
                return Err(format!(
                    "Intake {intake_number}: Document {document_number}: empty fileName"
                ));
            }
            if !names.insert(name) {
                return Err(format!(
                    "Intake {intake_number}: Document {document_number}: duplicate fileName"
                ));
            }
        }
    }
    let mut unlabelled = None;
    for entry in fs::read_dir(folder).map_err(io_message)? {
        let entry = entry.map_err(io_message)?;
        let name = entry.file_name();
        if !is_eml(&name) {
            continue;
        }
        if !files.remove(name.as_os_str()) {
            unlabelled.get_or_insert(name);
        } else if !entry
            .file_type()
            .map_err(|error| format!("{name:?}: {error}"))?
            .is_file()
        {
            return Err(format!("{name:?}: not a regular file"));
        }
    }
    if let Some(index) = intakes
        .iter()
        .position(|intake| files.contains(OsStr::new(&intake.file)))
    {
        return Err(format!(
            "Intake {}: no .eml with that exact file name",
            index + 1
        ));
    }
    if let Some(name) = unlabelled {
        return Err(format!("{name:?}: .eml has no label"));
    }
    Ok(intakes)
}
