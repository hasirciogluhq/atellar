//! Output of objects: tables, JSON and the formats of their cells.

use std::io::{self, Write};
use std::time::SystemTime;

use anyhow::Result;
use atellar_api::{EnumValue, Enumeration, Timestamp, system_time, v1};
use jiff::tz::TimeZone;

use crate::kinds::Row;
use crate::{Env, Output};

/// Left aligned columns, two spaces apart.
pub struct Table(Vec<Vec<String>>);

impl Table {
    pub fn new(columns: &[&str]) -> Self {
        Table(vec![columns.iter().map(|c| c.to_string()).collect()])
    }

    pub fn row(&mut self, cells: Vec<String>) {
        self.0.push(cells);
    }

    /// Writes the rows added since the last flush, aligned to each other.
    pub fn flush(&mut self, out: &mut dyn Write) -> io::Result<()> {
        let mut widths = vec![0; self.0.first().map_or(0, Vec::len)];
        for row in &self.0 {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = cell.chars().count().max(*width);
            }
        }
        let mut text = String::new();
        for row in self.0.drain(..) {
            let (last, cells) = row.split_last().expect("tables have columns");
            for (cell, width) in cells.iter().zip(&widths) {
                text += &format!("{cell:<width$}  ");
            }
            text += last;
            text.push('\n');
        }
        out.write_all(text.as_bytes())?;
        out.flush()
    }
}

impl Env<'_> {
    /// Writes objects as a table, or as JSON with `-o json`.
    pub fn print<R: Row>(&mut self, objects: &[R]) -> Result<()> {
        if self.output == Output::Json {
            return objects.iter().try_for_each(|o| self.print_json(o, false));
        }
        let mut table = Table::new(R::COLUMNS);
        for o in objects {
            table.row(o.row());
        }
        Ok(table.flush(self.out)?)
    }

    /// `values` as in [`Row::json`].
    pub fn print_json<R: Row>(&mut self, object: &R, values: bool) -> Result<()> {
        let mut json = serde_json::to_value(object)?;
        R::json(&mut json, values);
        sort_maps(&mut json);
        Ok(writeln!(self.out, "{json:#}")?)
    }
}

/// The JSON names of the API's map fields.
const MAPS: [&str; 8] =
    ["annotations", "clusterSelector", "data", "labels", "namespaceSelector", "nodeSelector", "selector", "values"];

/// Sorts the entries of map fields, which are hash maps in the messages; other
/// fields keep the order of the API.
fn sort_maps(json: &mut serde_json::Value) {
    match json {
        serde_json::Value::Object(fields) => {
            for (name, value) in fields {
                match value {
                    serde_json::Value::Object(map) if MAPS.contains(&name.as_str()) => map.sort_keys(),
                    value => sort_maps(value),
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(sort_maps),
        _ => {}
    }
}

/// How long ago an object was created, like "5m" or "3d".
pub fn age(meta: &v1::Meta) -> String {
    let Some(created) = meta.create_time.as_option() else { return String::new() };
    let secs = SystemTime::now().duration_since(system_time(created)).unwrap_or_default().as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..172_800 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// An enum value as the CLI spells it (see [`crate::spec::parse_enum`]):
/// `RESTART_POLICY_ON_FAILURE` is `on-failure`, an unset one is empty.
pub fn enum_name<E: Enumeration>(value: EnumValue<E>) -> String {
    if value.to_i32() == 0 { String::new() } else { atellar_api::enum_name(value).replace('_', "-") }
}

pub fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

pub const DATE: &str = "%Y-%m-%d";
pub const DATE_TIME: &str = "%Y-%m-%d %H:%M:%S";
pub const TIME: &str = "%H:%M:%S";

pub fn utc(t: &Timestamp, format: &str) -> String {
    in_zone(t, format, TimeZone::UTC)
}

/// A time in the operator's time zone.
pub fn local(t: &Timestamp, format: &str) -> String {
    in_zone(t, format, TimeZone::system())
}

fn in_zone(t: &Timestamp, format: &str, zone: TimeZone) -> String {
    jiff::Timestamp::new(t.seconds, t.nanos).unwrap_or_default().to_zoned_datetime(zone).strftime(format).to_string()
}
