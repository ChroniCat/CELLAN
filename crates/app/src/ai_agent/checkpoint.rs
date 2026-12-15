//! One encrypted resume record per saved workbook. The caller owns task ordering,
//! the credential-free serialization type and authorization of all file paths.
use serde::{
    Serialize,
    de::DeserializeOwned,
    ser::{
        self, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
        SerializeTupleStruct, SerializeTupleVariant, Serializer,
    },
};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::HashSet,
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

const MAX_JSON: usize = 8 * 1024 * 1024;
const MAX_BLOB: usize = MAX_JSON + 64 * 1024;

/// Hash the bytes actually read, including on replacement with a same-size file.
/// The caller supplies an already authorized host path, never a model argument.
pub(crate) fn fingerprint(path: &Path) -> Result<String, String> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ prevents writes and replacement during this single scan.
        options.share_mode(0x01);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("无法打开待核对文件：{e}"))?;
    let before = file
        .metadata()
        .map_err(|e| format!("读取文件信息失败：{e}"))?;
    if !before.is_file() {
        return Err("只能核对普通文件".into());
    }
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    let mut total = 0_u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("读取待核对文件失败：{e}")),
        };
        hash.update(&buf[..n]);
        total += n as u64;
    }
    let after = file
        .metadata()
        .map_err(|e| format!("复核文件信息失败：{e}"))?;
    if total != before.len()
        || total != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err("文件在校验期间发生变化，请重新核对".into());
    }
    Ok(hex::encode(hash.finalize()))
}

struct Slot {
    path: PathBuf,
    entropy: String,
}

fn slot(workbook: &Path) -> Result<Slot, String> {
    // The non-Windows audit shim is a passthrough. Never use it for storage.
    if !cfg!(windows) {
        return Err("当前平台不支持 Windows 用户加密任务记录".into());
    }
    if workbook.file_name().is_none() {
        return Err("工作簿路径无效".into());
    }
    let absolute = std::path::absolute(workbook).map_err(|e| format!("无法定位工作簿：{e}"))?;
    // Use a path key, not the file ID or bytes. A normal atomic workbook save
    // replaces both. Match the path conventions of sheetcore's backup timeline.
    let name = absolute
        .to_str()
        .ok_or("工作簿路径编码无效")?
        .replace('\\', "/")
        .to_lowercase();
    let normalized = if let Some(unc) = name.strip_prefix("//?/unc/") {
        format!("//{unc}")
    } else {
        name.strip_prefix("//?/").unwrap_or(&name).to_owned()
    };
    let key = hex::encode(Sha256::digest(normalized.as_bytes()));
    let app = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .ok_or("无法定位当前用户的本地应用数据目录")?
        .join("CELLAN");
    let dir = app.join("ai_checkpoints");
    // Never apply the private directory ACL to a redirected folder.
    for parent in [&app, &dir] {
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Err("任务存储目录不能是重解析点".into());
                    }
                }
                if !meta.is_dir() {
                    return Err("任务存储目录无效".into());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("检查任务存储目录失败：{e}")),
        }
    }
    Ok(Slot {
        path: dir.join(format!("{key}.dpapi")),
        entropy: format!("CELLAN-AI-CHECKPOINT-V1:{key}"),
    })
}

// Bound serialization before allocating or encrypting an oversized record.
#[derive(Default)]
struct Payload(Vec<u8>);

impl Write for Payload {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > MAX_JSON - self.0.len() {
            return Err(io::Error::other("任务记录超过 8 MiB"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Defense against accidentally passing a provider/config object as the task.
// User text is opaque and must already be sanitized by the task builder.
fn is_normalized_credential_bytes(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        b"apikey"
            | b"authorization"
            | b"password"
            | b"passphrase"
            | b"apisecret"
            | b"apitoken"
            | b"secretkey"
            | b"accesstoken"
            | b"refreshtoken"
            | b"clientsecret"
            | b"credentials"
            | b"privatekey"
            | b"bearertoken"
    )
}

fn is_credential_field(name: &str) -> bool {
    let mut buf = StackKeyBuf::new();
    let _ = fmt::Write::write_str(&mut buf, name);
    buf.matches_credential()
}

#[derive(Debug)]
struct KeyCheckError;

impl fmt::Display for KeyCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("key check")
    }
}

impl std::error::Error for KeyCheckError {}

impl ser::Error for KeyCheckError {
    fn custom<T: fmt::Display>(_msg: T) -> Self {
        Self
    }
}

/// Normalizing stack buffer that strips `_`/`-` and lowercases ASCII on the fly,
/// matching `is_credential_field` even for `Display`/`collect_str` keys padded with
/// arbitrary numbers of underscores or hyphens.
struct StackKeyBuf {
    buf: [u8; 20],
    len: usize,
    invalid: bool,
}

impl StackKeyBuf {
    fn new() -> Self {
        Self {
            buf: [0u8; 20],
            len: 0,
            invalid: false,
        }
    }

    fn matches_credential(&self) -> bool {
        !self.invalid && is_normalized_credential_bytes(&self.buf[..self.len])
    }
}

impl fmt::Write for StackKeyBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.invalid {
            return Ok(());
        }
        for b in s.bytes() {
            if b == b'_' || b == b'-' {
                continue;
            }
            if !b.is_ascii() || self.len >= self.buf.len() {
                self.invalid = true;
                return Ok(());
            }
            self.buf[self.len] = b.to_ascii_lowercase();
            self.len += 1;
        }
        Ok(())
    }
}

/// Zero-allocation map-key inspector that flags forbidden credential field names
/// across strings, newtype keys, unit enum variants, and `Display`-formatted keys.
struct KeyChecker<'a>(&'a Cell<bool>);

struct NoopCompound;

impl SerializeSeq for NoopCompound {
    type Ok = ();
    type Error = KeyCheckError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, _: &T) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn end(self) -> Result<(), KeyCheckError> {
        Ok(())
    }
}

impl SerializeTuple for NoopCompound {
    type Ok = ();
    type Error = KeyCheckError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, _: &T) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn end(self) -> Result<(), KeyCheckError> {
        Ok(())
    }
}

impl SerializeTupleStruct for NoopCompound {
    type Ok = ();
    type Error = KeyCheckError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, _: &T) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn end(self) -> Result<(), KeyCheckError> {
        Ok(())
    }
}

impl SerializeTupleVariant for NoopCompound {
    type Ok = ();
    type Error = KeyCheckError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, _: &T) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn end(self) -> Result<(), KeyCheckError> {
        Ok(())
    }
}

impl SerializeMap for NoopCompound {
    type Ok = ();
    type Error = KeyCheckError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, _: &T) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, _: &T) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn end(self) -> Result<(), KeyCheckError> {
        Ok(())
    }
}

impl SerializeStruct for NoopCompound {
    type Ok = ();
    type Error = KeyCheckError;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        _: &'static str,
        _: &T,
    ) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn end(self) -> Result<(), KeyCheckError> {
        Ok(())
    }
}

impl SerializeStructVariant for NoopCompound {
    type Ok = ();
    type Error = KeyCheckError;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        _: &'static str,
        _: &T,
    ) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn end(self) -> Result<(), KeyCheckError> {
        Ok(())
    }
}

impl Serializer for KeyChecker<'_> {
    type Ok = ();
    type Error = KeyCheckError;
    type SerializeSeq = NoopCompound;
    type SerializeTuple = NoopCompound;
    type SerializeTupleStruct = NoopCompound;
    type SerializeTupleVariant = NoopCompound;
    type SerializeMap = NoopCompound;
    type SerializeStruct = NoopCompound;
    type SerializeStructVariant = NoopCompound;

    fn serialize_bool(self, _: bool) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_i8(self, _: i8) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_i16(self, _: i16) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_i32(self, _: i32) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_i64(self, _: i64) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_i128(self, _: i128) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_u8(self, _: u8) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_u16(self, _: u16) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_u32(self, _: u32) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_u64(self, _: u64) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_u128(self, _: u128) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_f32(self, _: f32) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_f64(self, _: f64) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_char(self, _: char) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_str(self, v: &str) -> Result<(), KeyCheckError> {
        if is_credential_field(v) {
            self.0.set(true);
        }
        Ok(())
    }
    fn serialize_bytes(self, _: &[u8]) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_none(self) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), KeyCheckError> {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), KeyCheckError> { Ok(()) }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<(), KeyCheckError> {
        if is_credential_field(variant) {
            self.0.set(true);
        }
        Ok(())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), KeyCheckError> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), KeyCheckError> {
        Ok(())
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<NoopCompound, KeyCheckError> {
        Ok(NoopCompound)
    }
    fn serialize_tuple(self, _: usize) -> Result<NoopCompound, KeyCheckError> {
        Ok(NoopCompound)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<NoopCompound, KeyCheckError> {
        Ok(NoopCompound)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<NoopCompound, KeyCheckError> {
        Ok(NoopCompound)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<NoopCompound, KeyCheckError> {
        Ok(NoopCompound)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<NoopCompound, KeyCheckError> {
        Ok(NoopCompound)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<NoopCompound, KeyCheckError> {
        Ok(NoopCompound)
    }
    fn collect_str<T: fmt::Display + ?Sized>(self, value: &T) -> Result<(), KeyCheckError> {
        use fmt::Write as _;
        let mut buf = StackKeyBuf::new();
        let _ = write!(&mut buf, "{value}");
        if buf.matches_credential() {
            self.0.set(true);
        }
        Ok(())
    }
}

struct CheckedValue<'a, T: ?Sized> {
    value: &'a T,
    cred_found: &'a Cell<bool>,
}

impl<T: Serialize + ?Sized> Serialize for CheckedValue<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(CredentialGuardSerializer {
            inner: serializer,
            cred_found: self.cred_found,
        })
    }
}

/// Single-pass streaming serializer wrapper that rejects forbidden credential field names
/// during JSON emission without constructing a `serde_json::Value` DOM.
struct CredentialGuardSerializer<'a, S> {
    inner: S,
    cred_found: &'a Cell<bool>,
}

struct GuardedCompound<'a, C> {
    inner: C,
    cred_found: &'a Cell<bool>,
}

impl<C: SerializeSeq> SerializeSeq for GuardedCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.inner.serialize_element(&CheckedValue {
            value,
            cred_found: self.cred_found,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}

impl<C: SerializeTuple> SerializeTuple for GuardedCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.inner.serialize_element(&CheckedValue {
            value,
            cred_found: self.cred_found,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}

impl<C: SerializeTupleStruct> SerializeTupleStruct for GuardedCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.inner.serialize_field(&CheckedValue {
            value,
            cred_found: self.cred_found,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}

impl<C: SerializeTupleVariant> SerializeTupleVariant for GuardedCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.inner.serialize_field(&CheckedValue {
            value,
            cred_found: self.cred_found,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}

impl<C: SerializeMap> SerializeMap for GuardedCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Self::Error> {
        let _ = key.serialize(KeyChecker(self.cred_found));
        if self.cred_found.get() {
            return Err(ser::Error::custom("credential field rejected"));
        }
        self.inner.serialize_key(key)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Self::Error> {
        self.inner.serialize_value(&CheckedValue {
            value,
            cred_found: self.cred_found,
        })
    }
    fn serialize_entry<K: Serialize + ?Sized, V: Serialize + ?Sized>(
        &mut self,
        key: &K,
        value: &V,
    ) -> Result<(), Self::Error> {
        let _ = key.serialize(KeyChecker(self.cred_found));
        if self.cred_found.get() {
            return Err(ser::Error::custom("credential field rejected"));
        }
        self.inner.serialize_entry(
            key,
            &CheckedValue {
                value,
                cred_found: self.cred_found,
            },
        )
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}

impl<C: SerializeStruct> SerializeStruct for GuardedCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        if is_credential_field(key) {
            self.cred_found.set(true);
            return Err(ser::Error::custom("credential field rejected"));
        }
        self.inner.serialize_field(
            key,
            &CheckedValue {
                value,
                cred_found: self.cred_found,
            },
        )
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}

impl<C: SerializeStructVariant> SerializeStructVariant for GuardedCompound<'_, C> {
    type Ok = C::Ok;
    type Error = C::Error;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        if is_credential_field(key) {
            self.cred_found.set(true);
            return Err(ser::Error::custom("credential field rejected"));
        }
        self.inner.serialize_field(
            key,
            &CheckedValue {
                value,
                cred_found: self.cred_found,
            },
        )
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}

impl<'a, S: Serializer> Serializer for CredentialGuardSerializer<'a, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    type SerializeSeq = GuardedCompound<'a, S::SerializeSeq>;
    type SerializeTuple = GuardedCompound<'a, S::SerializeTuple>;
    type SerializeTupleStruct = GuardedCompound<'a, S::SerializeTupleStruct>;
    type SerializeTupleVariant = GuardedCompound<'a, S::SerializeTupleVariant>;
    type SerializeMap = GuardedCompound<'a, S::SerializeMap>;
    type SerializeStruct = GuardedCompound<'a, S::SerializeStruct>;
    type SerializeStructVariant = GuardedCompound<'a, S::SerializeStructVariant>;

    fn serialize_bool(self, v: bool) -> Result<Self::Ok, Self::Error> { self.inner.serialize_bool(v) }
    fn serialize_i8(self, v: i8) -> Result<Self::Ok, Self::Error> { self.inner.serialize_i8(v) }
    fn serialize_i16(self, v: i16) -> Result<Self::Ok, Self::Error> { self.inner.serialize_i16(v) }
    fn serialize_i32(self, v: i32) -> Result<Self::Ok, Self::Error> { self.inner.serialize_i32(v) }
    fn serialize_i64(self, v: i64) -> Result<Self::Ok, Self::Error> { self.inner.serialize_i64(v) }
    fn serialize_i128(self, v: i128) -> Result<Self::Ok, Self::Error> { self.inner.serialize_i128(v) }
    fn serialize_u8(self, v: u8) -> Result<Self::Ok, Self::Error> { self.inner.serialize_u8(v) }
    fn serialize_u16(self, v: u16) -> Result<Self::Ok, Self::Error> { self.inner.serialize_u16(v) }
    fn serialize_u32(self, v: u32) -> Result<Self::Ok, Self::Error> { self.inner.serialize_u32(v) }
    fn serialize_u64(self, v: u64) -> Result<Self::Ok, Self::Error> { self.inner.serialize_u64(v) }
    fn serialize_u128(self, v: u128) -> Result<Self::Ok, Self::Error> { self.inner.serialize_u128(v) }
    fn serialize_f32(self, v: f32) -> Result<Self::Ok, Self::Error> { self.inner.serialize_f32(v) }
    fn serialize_f64(self, v: f64) -> Result<Self::Ok, Self::Error> { self.inner.serialize_f64(v) }
    fn serialize_char(self, v: char) -> Result<Self::Ok, Self::Error> { self.inner.serialize_char(v) }
    fn serialize_str(self, v: &str) -> Result<Self::Ok, Self::Error> { self.inner.serialize_str(v) }
    fn serialize_bytes(self, v: &[u8]) -> Result<Self::Ok, Self::Error> { self.inner.serialize_bytes(v) }
    fn serialize_none(self) -> Result<Self::Ok, Self::Error> { self.inner.serialize_none() }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_some(&CheckedValue {
            value,
            cred_found: self.cred_found,
        })
    }
    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> { self.inner.serialize_unit() }
    fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_unit_struct(name)
    }
    fn serialize_unit_variant(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_unit_variant(name, variant_index, variant)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_newtype_struct(
            name,
            &CheckedValue {
                value,
                cred_found: self.cred_found,
            },
        )
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        if is_credential_field(variant) {
            self.cred_found.set(true);
            return Err(ser::Error::custom("credential field rejected"));
        }
        self.inner.serialize_newtype_variant(
            name,
            variant_index,
            variant,
            &CheckedValue {
                value,
                cred_found: self.cred_found,
            },
        )
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Ok(GuardedCompound {
            inner: self.inner.serialize_seq(len)?,
            cred_found: self.cred_found,
        })
    }
    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Ok(GuardedCompound {
            inner: self.inner.serialize_tuple(len)?,
            cred_found: self.cred_found,
        })
    }
    fn serialize_tuple_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Ok(GuardedCompound {
            inner: self.inner.serialize_tuple_struct(name, len)?,
            cred_found: self.cred_found,
        })
    }
    fn serialize_tuple_variant(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        if is_credential_field(variant) {
            self.cred_found.set(true);
            return Err(ser::Error::custom("credential field rejected"));
        }
        Ok(GuardedCompound {
            inner: self
                .inner
                .serialize_tuple_variant(name, variant_index, variant, len)?,
            cred_found: self.cred_found,
        })
    }
    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(GuardedCompound {
            inner: self.inner.serialize_map(len)?,
            cred_found: self.cred_found,
        })
    }
    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Ok(GuardedCompound {
            inner: self.inner.serialize_struct(name, len)?,
            cred_found: self.cred_found,
        })
    }
    fn serialize_struct_variant(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        if is_credential_field(variant) {
            self.cred_found.set(true);
            return Err(ser::Error::custom("credential field rejected"));
        }
        Ok(GuardedCompound {
            inner: self
                .inner
                .serialize_struct_variant(name, variant_index, variant, len)?,
            cred_found: self.cred_found,
        })
    }
    fn collect_str<T: fmt::Display + ?Sized>(self, value: &T) -> Result<Self::Ok, Self::Error> {
        self.inner.collect_str(value)
    }
}

const PROTECTED_DIRS_CAP: usize = 64;

fn protected_dirs() -> &'static Mutex<HashSet<PathBuf>> {
    static CACHE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(test)]
static PROTECT_DIR_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn ensure_protected_dir(dir: &Path, force: bool) -> Result<(), String> {
    if !force
        && let Ok(cache) = protected_dirs().lock()
        && cache.contains(dir)
    {
        return Ok(());
    }
    #[cfg(test)]
    PROTECT_DIR_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    sheetcore::backup::timeline::protect_directory(dir)
        .map_err(|e| format!("保护任务目录失败：{e}"))?;
    if let Ok(mut cache) = protected_dirs().lock() {
        if cache.len() >= PROTECTED_DIRS_CAP {
            cache.clear();
        }
        cache.insert(dir.to_path_buf());
    }
    Ok(())
}

pub(crate) fn save<T: Serialize + ?Sized>(workbook: &Path, task: &T) -> Result<(), String> {
    if !workbook.is_file() {
        return Err("只能为已保存的工作簿记录任务".into());
    }
    let Slot { path, entropy } = slot(workbook)?;
    let mut plain = Payload::default();
    let cred_found = Cell::new(false);
    let mut ser = serde_json::Serializer::new(&mut plain);
    let res = task.serialize(CredentialGuardSerializer {
        inner: &mut ser,
        cred_found: &cred_found,
    });
    if cred_found.get() {
        return Err("任务中含凭据字段，已拒绝保存".into());
    }
    res.map_err(|_| "任务无法序列化或超过 8 MiB")?;
    let blob = sheetcore::audit::dpapi_protect(&plain.0, entropy.as_bytes())
        .map_err(|_| "Windows 用户加密失败，未保存任务")?;
    if blob.is_empty() || blob.len() > MAX_BLOB {
        return Err("加密任务记录长度无效".into());
    }
    let dir = path.parent().ok_or("任务目录无效")?;
    ensure_protected_dir(dir, false)?;
    let nonce = getrandom::u64().map_err(|_| "生成任务临时文件名失败")?;
    let tmp = dir.join(format!(".{nonce:016x}.tmp"));
    let mut file = match File::options().write(true).create_new(true).open(&tmp) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Ok(mut cache) = protected_dirs().lock() {
                cache.remove(dir);
            }
            ensure_protected_dir(dir, true)?;
            File::options()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| format!("创建任务临时文件失败：{e}"))?
        }
        Err(e) => return Err(format!("创建任务临时文件失败：{e}")),
    };
    let written = file.write_all(&blob).and_then(|_| file.sync_all());
    drop(file);
    // Same directory and volume. Never delete the old record before replacement.
    if let Err(e) = written.and_then(|_| fs::rename(&tmp, &path)) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存任务记录失败：{e}"));
    }
    Ok(())
}

pub(crate) fn load<T: DeserializeOwned>(workbook: &Path) -> Result<Option<T>, String> {
    let Slot { path, entropy } = slot(workbook)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("打开任务记录失败：{e}")),
    };
    let mut blob = Vec::new();
    file.take((MAX_BLOB + 1) as u64)
        .read_to_end(&mut blob)
        .map_err(|e| format!("读取任务记录失败：{e}"))?;
    if blob.is_empty() || blob.len() > MAX_BLOB {
        return Err("任务记录已损坏或过大".into());
    }
    let plain = sheetcore::audit::dpapi_unprotect(&blob, entropy.as_bytes())
        .map_err(|_| "任务记录已损坏或不属于当前用户和工作簿")?;
    if plain.len() > MAX_JSON {
        return Err("解密后的任务记录过大".into());
    }
    serde_json::from_slice(&plain)
        .map(Some)
        .map_err(|_| "任务记录格式无效或版本不兼容".into())
}

pub(crate) fn remove(workbook: &Path) -> Result<(), String> {
    match fs::remove_file(slot(workbook)?.path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("删除任务记录失败：{e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use serde_json::{Value, json};

    #[test]
    #[cfg(windows)]
    fn checkpoint_encrypts_replaces_and_isolates_saved_workbooks() {
        let env = TestEnv::new("ai-checkpoint-save");
        let first = env.path("项目.xlsx");
        let second = env.path("other.xlsx");
        let dir = env.profile().join("CELLAN").join("ai_checkpoints");
        assert!(save(&first, &json!({"step":1})).is_err());
        fs::write(&first, b"same workbook bytes").unwrap();
        fs::write(&second, b"same workbook bytes").unwrap();
        assert!(load::<Value>(&first).unwrap().is_none());
        remove(&first).unwrap();
        assert!(!dir.exists());

        let marker = "checkpoint-only-private-task-marker";
        let old = json!({"step":1, "label":marker, "workbook":fingerprint(&first).unwrap()});
        save(&first, &old).unwrap();
        let path = slot(&first).unwrap().path;
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert!(!path.file_name().unwrap().to_string_lossy().contains("项目"));
        let encrypted = fs::read(&path).unwrap();
        assert!(
            !encrypted
                .windows(marker.len())
                .any(|w| w == marker.as_bytes())
        );
        assert_eq!(load::<Value>(&first).unwrap(), Some(old.clone()));
        assert_eq!(
            load::<Value>(&first.canonicalize().unwrap()).unwrap(),
            Some(old.clone())
        );
        assert!(load::<Value>(&second).unwrap().is_none());

        save(&second, &old).unwrap();
        let new = json!({"step":2, "label":"后续任务"});
        save(&first, &new).unwrap();
        assert_eq!(load::<Value>(&first).unwrap(), Some(new));
        assert_eq!(load::<Value>(&second).unwrap(), Some(old.clone()));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_file(&first).unwrap();
        remove(&first).unwrap();
        remove(&first).unwrap();
        assert!(load::<Value>(&first).unwrap().is_none());
        assert_eq!(load::<Value>(&second).unwrap(), Some(old));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    #[cfg(windows)]
    fn checkpoint_rejects_damaged_misbound_and_credential_records() {
        let env = TestEnv::new("ai-checkpoint-reject");
        let book = env.path("saved.xlsx");
        let other = env.path("other.xlsx");
        fs::write(&book, b"first book").unwrap();
        fs::write(&other, b"second book").unwrap();
        let task = json!({"batches":[1,2],"step":4});
        save(&book, &task).unwrap();
        let path = slot(&book).unwrap().path;
        let old = fs::read(&path).unwrap();
        for rejected in [
            json!({"provider":{"api_key":"test-only"}}),
            json!({"nested":[{"accessToken":"test-only"}]}),
            json!({"headers":{"Authorization":"test-only"}}),
        ] {
            assert!(save(&book, &rejected).is_err());
        }
        assert!(save(&book, &"x".repeat(MAX_JSON + 1)).is_err());
        assert_eq!(fs::read(&path).unwrap(), old);
        assert_eq!(load::<Value>(&book).unwrap(), Some(task));
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        // Force a rename failure after the encrypted temporary file has been
        // flushed. Only this test's empty destination directory may remain.
        let blocked = slot(&other).unwrap().path;
        fs::create_dir(&blocked).unwrap();
        assert!(save(&other, &json!({"step":5})).is_err());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
        assert_eq!(fs::read(&path).unwrap(), old);
        fs::remove_dir(&blocked).unwrap();
        fs::write(&blocked, &old).unwrap();
        assert!(load::<Value>(&other).is_err());
        assert!(load::<Vec<u32>>(&book).is_err());
        fs::write(&path, &old[..old.len() / 2]).unwrap();
        assert!(load::<Value>(&book).is_err());
        File::create(&path)
            .unwrap()
            .set_len((MAX_BLOB + 1) as u64)
            .unwrap();
        assert!(load::<Value>(&book).is_err());
        remove(&book).unwrap();
        assert!(load::<Value>(&book).unwrap().is_none());
    }

    #[test]
    fn checkpoint_fingerprint_tracks_same_length_edits_and_missing_files() {
        let env = TestEnv::new("ai-checkpoint-hash");
        for name in ["saved.xlsx", "source.csv", "export.pdf"] {
            let file = env.path(name);
            assert!(fingerprint(&file).is_err());
            fs::write(&file, b"abc").unwrap();
            let initial = fingerprint(&file).unwrap();
            assert_eq!(
                initial,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            );
            fs::write(&file, b"abd").unwrap();
            assert_ne!(fingerprint(&file).unwrap(), initial);
        }
        let big = env.path("many-blocks.bin");
        let bytes = vec![0x42_u8; 300_001];
        fs::write(&big, &bytes).unwrap();
        assert_eq!(
            fingerprint(&big).unwrap(),
            hex::encode(Sha256::digest(&bytes))
        );
        assert!(fingerprint(env.root()).is_err());
    }

    #[test]
    #[cfg(windows)]
    fn checkpoint_streaming_guard_catches_nested_structs_maps_enums_flatten_and_caches_dir_acl() {
        use serde::Serialize;
        use std::collections::BTreeMap;
        use std::sync::atomic::Ordering;

        let env = TestEnv::new("ai-checkpoint-stream-guard");
        let book = env.path("book.xlsx");
        fs::write(&book, b"workbook").unwrap();

        #[derive(Serialize)]
        struct NestedSecret {
            #[serde(rename = "api-key")]
            key: String,
        }
        #[derive(Serialize)]
        struct FlatInner {
            #[serde(rename = "client_secret")]
            secret: String,
        }
        #[derive(Serialize)]
        struct FlatOuter {
            step: u32,
            #[serde(flatten)]
            inner: FlatInner,
        }
        #[derive(Serialize)]
        enum VariantSecret {
            BearerToken(String),
            Nested { refresh_token: String },
        }
        #[derive(Serialize)]
        struct SafeStruct {
            step: u32,
            token_count: usize,
            label: String,
            nested: Vec<BTreeMap<String, String>>,
        }

        // Reject all forbidden credential keys across structs, flatten, enums, and maps.
        assert!(save(&book, &NestedSecret { key: "x".into() }).is_err());
        assert!(
            save(
                &book,
                &FlatOuter {
                    step: 1,
                    inner: FlatInner { secret: "s".into() }
                }
            )
            .is_err()
        );
        assert!(save(&book, &VariantSecret::BearerToken("b".into())).is_err());
        assert!(
            save(
                &book,
                &VariantSecret::Nested {
                    refresh_token: "r".into()
                }
            )
            .is_err()
        );
        // `Display` / `collect_str` map keys padded with >50 leading underscores/hyphens must
        // still be caught without overflowing `StackKeyBuf`.
        struct PaddedDisplayKey;
        impl Serialize for PaddedDisplayKey {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(&format_args!(
                    "{}__API---KEY{}",
                    "_".repeat(72),
                    "-".repeat(16)
                ))
            }
        }
        struct PaddedDisplayMap;
        impl Serialize for PaddedDisplayMap {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut m = serializer.serialize_map(Some(1))?;
                m.serialize_entry(&PaddedDisplayKey, "redacted")?;
                m.end()
            }
        }
        let padded_err = save(&book, &PaddedDisplayMap).unwrap_err();
        assert!(
            padded_err.contains("凭据"),
            "padded collect_str key must be rejected as credential, got {padded_err}"
        );
        for key in [
            "api_key",
            "API-KEY",
            "Authorization",
            "password",
            "pass_phrase",
            "apiSecret",
            "api-token",
            "SECRET_KEY",
            "accessToken",
            "refresh-token",
            "clientSecret",
            "credentials",
            "private_key",
            "bearer_token",
        ] {
            let mut map = BTreeMap::new();
            map.insert(key.to_owned(), "redacted");
            let err = save(&book, &map).unwrap_err();
            assert!(
                err.contains("凭据"),
                "expected credential rejection for key {key}, got {err}"
            );
        }

        // Opaque string values containing credential keywords and benign field names are allowed.
        let mut inner_map = BTreeMap::new();
        inner_map.insert("note".into(), "text mentioning api_key and password".into());
        let safe = SafeStruct {
            step: 3,
            token_count: 42,
            label: "authorization summary".into(),
            nested: vec![inner_map],
        };
        let calls_before = PROTECT_DIR_CALLS.load(Ordering::Relaxed);
        save(&book, &safe).unwrap();
        let calls_after_first = PROTECT_DIR_CALLS.load(Ordering::Relaxed);
        assert_eq!(
            calls_after_first - calls_before,
            1,
            "first save to a new directory must call protect_directory once"
        );
        for step in 4..8 {
            save(&book, &json!({"step": step})).unwrap();
        }
        assert_eq!(
            PROTECT_DIR_CALLS.load(Ordering::Relaxed),
            calls_after_first,
            "subsequent saves to the same directory must reuse the cached ACL protection"
        );
        assert_eq!(load::<Value>(&book).unwrap(), Some(json!({"step": 7})));

        // If the directory is removed externally, save evicts the cache, recreates & re-protects it.
        let dir = env.profile().join("CELLAN").join("ai_checkpoints");
        fs::remove_dir_all(&dir).unwrap();
        save(&book, &json!({"step": 8})).unwrap();
        assert_eq!(
            PROTECT_DIR_CALLS.load(Ordering::Relaxed),
            calls_after_first + 1,
            "recreating a deleted checkpoint dir must re-apply protect_directory"
        );
        assert_eq!(load::<Value>(&book).unwrap(), Some(json!({"step": 8})));
    }
}
