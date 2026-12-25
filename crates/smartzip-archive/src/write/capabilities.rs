//! Convert only portable fields; never serialize a live request to strip it.
use super::*;
pub use smartzip_config::compression::{capabilities, Capabilities, CAPABILITIES, FORMATS};
use smartzip_config::compression::{
    portable_method, portable_pattern, portable_property, CompressionPreset as Preset,
};

impl WriteOptions {
    pub fn preset(&self) -> serde_json::Value {
        let p = Preset {
            format: capabilities(&self.format)
                .map_or("", |v| v.format)
                .to_owned(),
            level: self.level,
            method: self.method.clone().filter(|m| portable_method(m)),
            dictionary_bytes: self.dictionary_bytes,
            threads: self.threads,
            solid: self.solid,
            volume_bytes: self.volume_bytes,
            encrypt_headers: self.encrypt_headers,
            properties: self
                .properties
                .iter()
                .filter(|(k, v)| portable_property(k, v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            include: self
                .include
                .iter()
                .filter(|v| portable_pattern(v))
                .cloned()
                .collect(),
            exclude: self
                .exclude
                .iter()
                .filter(|v| portable_pattern(v))
                .cloned()
                .collect(),
            contents_only: self.contents_only,
            flatten: self.flatten,
        };
        serde_json::to_value(p).expect("preset has only JSON-compatible keys")
    }
    pub fn from_preset(value: serde_json::Value) -> io::Result<Self> {
        let p: Preset = serde_json::from_value(value)
            .map_err(|_| invalid("invalid or unrecognized compression preset field"))?;
        p.validate()?;
        let options = Self {
            format: p.format,
            level: p.level,
            method: p.method,
            dictionary_bytes: p.dictionary_bytes,
            threads: p.threads,
            solid: p.solid,
            volume_bytes: p.volume_bytes,
            encrypt_headers: p.encrypt_headers,
            properties: p.properties,
            include: p.include,
            exclude: p.exclude,
            contents_only: p.contents_only,
            flatten: p.flatten,
            ..Default::default()
        };
        options::validate_common(&options)?;
        if let Some(caps) = capabilities(&options.format) {
            options::validate_codec(&options, caps)?;
        }
        Ok(options)
    }
}
