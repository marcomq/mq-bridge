//! JSON to Python values and back, without a `serde_json::Value` in between.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;

use pyo3::conversion::IntoPyObjectExt;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use serde::de::{DeserializeSeed, Error as DeError, MapAccess, SeqAccess, Visitor};
use serde::ser::{Error as SerError, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::Value as JsonValue;

const MAX_JSON_DEPTH: usize = 64;

struct PyJsonDecodeSeed<'py> {
    py: Python<'py>,
}

struct PyJsonDecodeVisitor<'py> {
    py: Python<'py>,
}

impl<'de, 'py> DeserializeSeed<'de> for PyJsonDecodeSeed<'py> {
    type Value = Py<PyAny>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(PyJsonDecodeVisitor { py: self.py })
    }
}

impl<'de, 'py> Visitor<'de> for PyJsonDecodeVisitor<'py> {
    type Value = Py<PyAny>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(self.py.None())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(self.py.None())
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        PyJsonDecodeSeed { py: self.py }.deserialize(deserializer)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: DeError,
    {
        value.into_py_any(self.py).map_err(E::custom)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let list = PyList::empty(self.py);
        while let Some(value) = seq.next_element_seed(PyJsonDecodeSeed { py: self.py })? {
            list.append(value.bind(self.py)).map_err(A::Error::custom)?;
        }
        Ok(list.into_any().unbind())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let dict = PyDict::new(self.py);
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(PyJsonDecodeSeed { py: self.py })?;
            dict.set_item(key, value.bind(self.py))
                .map_err(A::Error::custom)?;
        }
        Ok(dict.into_any().unbind())
    }
}

struct PyJsonEncodeContext {
    seen: RefCell<HashSet<usize>>,
}

struct PyJsonEncodeValue<'a, 'py> {
    obj: &'a Bound<'py, PyAny>,
    ctx: &'a PyJsonEncodeContext,
    depth: usize,
}

struct PyJsonContainerGuard<'a> {
    ctx: &'a PyJsonEncodeContext,
    ptr: usize,
}

impl Drop for PyJsonContainerGuard<'_> {
    fn drop(&mut self) {
        self.ctx.seen.borrow_mut().remove(&self.ptr);
    }
}

impl<'a, 'py> PyJsonEncodeValue<'a, 'py> {
    fn enter_container<E>(&self, ptr: usize) -> Result<PyJsonContainerGuard<'a>, E>
    where
        E: SerError,
    {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(E::custom(format!(
                "Python value exceeds the maximum JSON nesting depth of {MAX_JSON_DEPTH}"
            )));
        }

        let mut seen = self.ctx.seen.borrow_mut();
        if !seen.insert(ptr) {
            return Err(E::custom(
                "Cyclic Python container values are not supported",
            ));
        }
        Ok(PyJsonContainerGuard { ctx: self.ctx, ptr })
    }
}

impl Serialize for PyJsonEncodeValue<'_, '_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.obj.is_none() {
            return serializer.serialize_none();
        }

        // Exact builtin types first: each failed `extract` below raises and discards a PyErr.
        if let Ok(value) = self.obj.cast_exact::<PyString>() {
            return serializer.serialize_str(&value.to_cow().map_err(S::Error::custom)?);
        }
        if let Ok(value) = self.obj.cast_exact::<PyBool>() {
            return serializer.serialize_bool(value.is_true());
        }
        if self.obj.is_exact_instance_of::<PyInt>() {
            if let Ok(value) = self.obj.extract::<i64>() {
                return serializer.serialize_i64(value);
            }
        }
        if let Ok(value) = self.obj.cast_exact::<PyFloat>() {
            let value = value.value();
            if !value.is_finite() {
                return Err(S::Error::custom("NaN and infinity are not valid JSON"));
            }
            return serializer.serialize_f64(value);
        }

        if let Ok(dict) = self.obj.cast::<PyDict>() {
            let _guard = self.enter_container::<S::Error>(dict.as_ptr() as usize)?;
            let mut map = serializer.serialize_map(Some(dict.len()))?;
            for (key, value) in dict.iter() {
                let key = key.extract::<String>().map_err(S::Error::custom)?;
                map.serialize_entry(
                    &key,
                    &PyJsonEncodeValue {
                        obj: &value,
                        ctx: self.ctx,
                        depth: self.depth + 1,
                    },
                )?;
            }
            return map.end();
        }

        if let Ok(list) = self.obj.cast::<PyList>() {
            let _guard = self.enter_container::<S::Error>(list.as_ptr() as usize)?;
            let mut seq = serializer.serialize_seq(Some(list.len()))?;
            for value in list.iter() {
                seq.serialize_element(&PyJsonEncodeValue {
                    obj: &value,
                    ctx: self.ctx,
                    depth: self.depth + 1,
                })?;
            }
            return seq.end();
        }

        if let Ok(tuple) = self.obj.cast::<PyTuple>() {
            let _guard = self.enter_container::<S::Error>(tuple.as_ptr() as usize)?;
            let mut seq = serializer.serialize_seq(Some(tuple.len()))?;
            for value in tuple.iter() {
                seq.serialize_element(&PyJsonEncodeValue {
                    obj: &value,
                    ctx: self.ctx,
                    depth: self.depth + 1,
                })?;
            }
            return seq.end();
        }

        if let Ok(value) = self.obj.extract::<bool>() {
            return serializer.serialize_bool(value);
        }

        if let Ok(value) = self.obj.extract::<i64>() {
            return serializer.serialize_i64(value);
        }

        if let Ok(value) = self.obj.extract::<u64>() {
            return serializer.serialize_u64(value);
        }

        if let Ok(value) = self.obj.extract::<f64>() {
            if !value.is_finite() {
                return Err(S::Error::custom("NaN and infinity are not valid JSON"));
            }
            return serializer.serialize_f64(value);
        }

        if let Ok(value) = self.obj.extract::<String>() {
            return serializer.serialize_str(&value);
        }

        Err(S::Error::custom(
            "Python value must be a JSON scalar, list, tuple, or dict",
        ))
    }
}

pub(super) fn json_bytes_to_python(py: Python<'_>, payload: &[u8]) -> PyResult<Py<PyAny>> {
    let mut deserializer = serde_json::Deserializer::from_slice(payload);
    let value = PyJsonDecodeSeed { py }
        .deserialize(&mut deserializer)
        .map_err(|err| PyValueError::new_err(format!("failed to decode JSON payload: {err}")))?;
    deserializer
        .end()
        .map_err(|err| PyValueError::new_err(format!("failed to decode JSON payload: {err}")))?;
    Ok(value)
}

/// A Python value as JSON, for the fields of `Caller.call`.
pub(super) fn python_json_value(obj: &Bound<'_, PyAny>) -> PyResult<JsonValue> {
    serde_json::from_slice(&python_to_json_bytes(obj)?)
        .map_err(|err| PyValueError::new_err(format!("failed to encode JSON: {err}")))
}

pub(super) fn python_to_json_bytes(obj: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    let ctx = PyJsonEncodeContext {
        seen: RefCell::new(HashSet::new()),
    };
    let mut payload = Vec::new();
    let mut serializer = serde_json::Serializer::new(&mut payload);
    PyJsonEncodeValue {
        obj,
        ctx: &ctx,
        depth: 0,
    }
    .serialize(&mut serializer)
    .map_err(|err| PyValueError::new_err(format!("failed to serialize JSON payload: {err}")))?;
    Ok(payload)
}

pub(super) fn json_to_python(py: Python<'_>, value: &JsonValue) -> PyResult<Py<PyAny>> {
    let payload = serde_json::to_vec(value)
        .map_err(|err| PyValueError::new_err(format!("failed to serialize JSON payload: {err}")))?;
    json_bytes_to_python(py, &payload)
}

#[cfg(test)]
pub(super) fn python_to_json(obj: &Bound<'_, PyAny>) -> PyResult<JsonValue> {
    let payload = python_to_json_bytes(obj)?;
    serde_json::from_slice(&payload)
        .map_err(|err| PyValueError::new_err(format!("failed to serialize JSON payload: {err}")))
}
