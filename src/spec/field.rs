//! What one layer of a task's definition says about each value, and the
//! one way layers lie over each other.
//!
//! A layer is a struct of [`Field`]s that `layer!` makes from a list of
//! fields and their keys. `defaults`, a config entry, and what was
//! changed in the runner are each one. Laid over each other with `over`,
//! they give what a task has. What was changed is what the user set, kept
//! as such, and never worked out from values.

use anyhow::Result;
use indexmap::IndexMap;
use serde_yaml::{Mapping, Value};

use crate::cfg::{CfgCx, CfgNode};

/// What one layer says about one value.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Field<T> {
  /// Says nothing: the layer below decides.
  #[default]
  Inherit,
  Set(T),
  /// Takes away what the layers below say: `null`.
  Clear,
}

/// A value a field can hold.
pub trait Part: Clone + PartialEq + Sized {
  fn read(node: &CfgNode<'_>, cx: &CfgCx) -> Result<Self>;

  /// As an entry has it, with paths whole and deps from the root.
  fn write(&self) -> Value;

  /// The member values of a whole reset, when this value is composed
  /// of a fixed set of fields.
  fn reset_parts() -> Option<Self> {
    None
  }

  /// Whether this value can be omitted from a layer.
  fn is_empty(&self) -> bool {
    false
  }

  /// Laid over `below`: in its place, unless a layer.
  fn over(&self, _below: &Self) -> Self {
    self.clone()
  }
}

impl<T> Field<T> {
  pub fn is_inherit(&self) -> bool {
    matches!(self, Field::Inherit)
  }

  /// What it gives: a value, `Some(None)` when it clears, or `None` when
  /// it says nothing.
  pub fn get(&self) -> Option<Option<&T>> {
    match self {
      Field::Inherit => None,
      Field::Set(value) => Some(Some(value)),
      Field::Clear => Some(None),
    }
  }

  /// The value it gives, if any.
  pub fn value(&self) -> Option<&T> {
    self.get().flatten()
  }

  /// A value, or nothing to say: `Inherit`.
  pub fn given(value: Option<T>) -> Field<T> {
    value.map_or(Field::Inherit, Field::Set)
  }

  /// A value, or nothing: `Clear`.
  pub fn of(value: Option<T>) -> Field<T> {
    match value {
      Some(value) => Field::Set(value),
      None => Field::Clear,
    }
  }
}

impl<T: Part> Field<T> {
  /// Without a comparison layer, include explicit settings, even clears.
  /// Otherwise compare effective values, treating both kinds of absence alike.
  pub fn include_key(&self, other: Option<&Self>) -> bool {
    match other {
      Some(other) => self.value() != other.value(),
      None => !self.is_inherit(),
    }
  }

  pub fn read(node: Option<CfgNode<'_>>, cx: &CfgCx) -> Result<Field<T>> {
    match node {
      None => Ok(Field::Inherit),
      Some(node) if node.is_null() => Ok(Field::Clear),
      Some(node) => T::read(&node, cx).map(Field::from_parts),
    }
  }

  /// As a file writes it: `None` when it says nothing.
  pub fn write(&self) -> Option<Value> {
    match self {
      Field::Inherit => None,
      Field::Set(value) => Some(value.write()),
      Field::Clear => Some(Value::Null),
    }
  }

  /// Nested layers merge part by part. Other values take the place of
  /// the value below.
  pub fn over(&self, below: &Field<T>) -> Field<T> {
    match (self, below) {
      (Field::Inherit, below) => below.clone(),
      (Field::Set(a), Field::Set(b)) => Field::from_parts(a.over(b)),
      (Field::Set(a), Field::Clear) => match T::reset_parts() {
        Some(reset) => Field::from_parts(a.over(&reset)),
        None => self.clone(),
      },
      (this, _) => this.clone(),
    }
  }

  pub fn from_parts(parts: T) -> Self {
    if parts.is_empty() {
      Field::Inherit
    } else if T::reset_parts().as_ref() == Some(&parts) {
      Field::Clear
    } else {
      Field::Set(parts)
    }
  }

  pub fn parts(&self) -> Option<T> {
    match self {
      Field::Clear => T::reset_parts(),
      _ => self.value().cloned(),
    }
  }

  pub fn edit_parts(&mut self, edit: impl FnOnce(&mut T))
  where
    T: Default,
  {
    let mut parts = self.parts().unwrap_or_default();
    edit(&mut parts);
    *self = Self::from_parts(parts);
  }
}

/// Makes a layer: a struct of [`Field`]s, each written under its key, in
/// the order given.
macro_rules! layer {
  (
    $(#[$meta:meta])*
    pub struct $name:ident {
      $(
        $(#[$fmeta:meta])*
        $field:ident: $ty:ty = $key:literal,
      )*
    }
  ) => {
    $(#[$meta])*
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct $name {
      $($(#[$fmeta])* pub $field: $crate::spec::field::Field<$ty>,)*
    }

    impl $name {
      /// Its keys, in the order a file writes them.
      pub const KEYS: &'static [&'static str] =
        &[$($key,)*];

      /// Each field `obj` has; the caller checks the keys first.
      pub fn read_fields(
        obj: &$crate::cfg::CfgObj<'_>,
        cx: &$crate::cfg::CfgCx,
      ) -> anyhow::Result<$name> {
        Ok($name {
          $($field: $crate::spec::field::Field::read(obj.get($key), cx)?,)*
        })
      }

      /// The fields it says, under their keys.
      pub fn write(&self) -> serde_yaml::Mapping {
        let mut map = serde_yaml::Mapping::new();
        $(
          if let Some(value) = self.$field.write() {
            map.insert(serde_yaml::Value::from($key), value);
          }
        )*
        map
      }

      /// Top-level keys explicitly set here, or, given another layer,
      /// the keys whose values differ. Members are handled by the caller.
      fn field_keys(&self, other: Option<&Self>) -> Vec<&'static str> {
        let mut keys = Vec::new();
        $(
          if self.$field.include_key(other.map(|rhs| &rhs.$field)) {
            keys.push($key);
          }
        )*
        keys
      }

      /// Render one effective field for a preview.
      fn field_value(&self, key: &str) -> Option<serde_yaml::Value> {
        match key {
          $($key => Some($crate::spec::field::Part::write(self.$field.value()?)),)*
          _ => None,
        }
      }

      /// This layer laid over `below`.
      pub fn over(&self, below: &$name) -> $name {
        $name { $($field: self.$field.over(&below.$field),)* }
      }

      /// Says of `key` what `from` says of it.
      #[allow(dead_code)]
      fn take_key(&mut self, key: &str, from: &$name) {
        match key {
          $($key => self.$field = from.$field.clone(),)*
          _ => (),
        }
      }

      /// Whether it says nothing.
      pub fn is_empty(&self) -> bool {
        $(self.$field.is_inherit() &&)* true
      }

      #[allow(dead_code)]
      fn cleared() -> Self {
        Self { $($field: $crate::spec::field::Field::Clear,)* }
      }
    }
  };
}
pub(crate) use layer;

/// A layer keyed by name, as `env` is. It says nothing of a name it does
/// not have, and never has one as `Inherit`. One it has as `Clear` is
/// taken away.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Map<T>(pub IndexMap<String, Field<T>>);

impl<T> Map<T> {
  /// What it says for `name`.
  pub fn get(&self, name: &str) -> Option<&Field<T>> {
    self.0.get(name)
  }
}

impl<T: Part> Part for Map<T> {
  fn is_empty(&self) -> bool {
    self.0.is_empty()
  }

  fn read(node: &CfgNode<'_>, cx: &CfgCx) -> Result<Self> {
    let obj = node.as_obj()?;
    let fields = obj.iter().map(|(name, value)| {
      Ok((name.to_string(), Field::read(Some(value), cx)?))
    });
    Ok(Map(fields.collect::<Result<_>>()?))
  }

  fn write(&self) -> Value {
    let entries = self.0.iter().filter_map(|(name, field)| {
      Some((Value::from(name.as_str()), field.write()?))
    });
    Value::Mapping(entries.collect::<Mapping>())
  }

  fn over(&self, below: &Self) -> Self {
    let mut map = below.0.clone();
    map.extend(self.0.clone());
    Map(map)
  }
}
