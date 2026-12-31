use std::{
    hash::{Hash, Hasher},
    mem,
    sync::Arc,
};

use tiny_skia_path::{NonZeroRect, Path, PathVerb, Point, Rect, Transform};

/// `Hash` for types that cannot implement it: floats and the types of other crates.
pub trait CustomHash {
    fn custom_hash<H: Hasher>(&self, state: &mut H);

    fn custom_hash_slice<H: Hasher>(data: &[Self], state: &mut H)
    where
        Self: Sized,
    {
        let newlen = mem::size_of_val(data);
        let ptr = data.as_ptr() as *const u8;
        // SAFETY: `ptr` is valid and aligned, as this macro is only used
        // for numeric primitives which have no padding. The new slice only
        // spans across `data` and is never mutated, and its total size is the
        // same as the original `data` so it can't be over `isize::MAX`.
        state.write(unsafe { core::slice::from_raw_parts(ptr, newlen) })
    }
}

impl CustomHash for NonZeroRect {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        self.x().to_bits().hash(state);
        self.y().to_bits().hash(state);
        self.width().to_bits().hash(state);
        self.height().to_bits().hash(state);
    }
}

impl CustomHash for Transform {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        self.sx.to_bits().hash(state);
        self.kx.to_bits().hash(state);
        self.ky.to_bits().hash(state);
        self.sy.to_bits().hash(state);
        self.tx.to_bits().hash(state);
        self.ty.to_bits().hash(state);
    }
}

impl CustomHash for Rect {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        self.x().to_bits().hash(state);
        self.y().to_bits().hash(state);
        self.width().to_bits().hash(state);
        self.height().to_bits().hash(state);
    }
}

impl CustomHash for PathVerb {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        match self {
            PathVerb::Move => 0.hash(state),
            PathVerb::Line => 1.hash(state),
            PathVerb::Quad => 2.hash(state),
            PathVerb::Cubic => 3.hash(state),
            PathVerb::Close => 4.hash(state),
        }
    }
}

impl CustomHash for Point {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        self.x.to_bits().hash(state);
        self.y.to_bits().hash(state);
    }
}

impl CustomHash for Path {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        CustomHash::custom_hash_slice(self.verbs(), state);
        CustomHash::custom_hash_slice(self.points(), state);
        self.bounds().custom_hash(state);
    }
}

impl CustomHash for f32 {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        self.to_bits().hash(state);
    }
}

impl<T: CustomHash> CustomHash for Option<T> {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        self.is_some().hash(state);
        if let Some(value) = self {
            value.custom_hash(state);
        }
    }
}

impl<T: CustomHash> CustomHash for Vec<T> {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        self.len().hash(state);
        for value in self {
            value.custom_hash(state);
        }
    }
}

impl<T: CustomHash> CustomHash for Arc<T> {
    fn custom_hash<H: Hasher>(&self, state: &mut H) {
        (**self).custom_hash(state);
    }
}

/// A field in [`impl_hash`]. `(&Field(value)).hash_field(state)` uses [`CustomHash`] when the
/// type has it and `Hash` otherwise: method lookup tries the impl for `Field` before the one
/// for `&Field`. A type with neither does not compile.
pub(crate) struct Field<'a, T: ?Sized>(pub(crate) &'a T);

pub(crate) trait ViaCustomHash {
    fn hash_field<H: Hasher>(&self, state: &mut H);
}

impl<T: CustomHash + ?Sized> ViaCustomHash for Field<'_, T> {
    fn hash_field<H: Hasher>(&self, state: &mut H) {
        self.0.custom_hash(state);
    }
}

pub(crate) trait ViaHash {
    fn hash_field<H: Hasher>(&self, state: &mut H);
}

impl<T: Hash + ?Sized> ViaHash for &Field<'_, T> {
    fn hash_field<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

/// Hashes the listed values with [`CustomHash`] or `Hash`.
macro_rules! hash_fields {
    ($state:expr, $($field:expr),* $(,)?) => {{
        #[allow(unused_imports)]
        use $crate::hashers::{ViaCustomHash as _, ViaHash as _};
        $((&$crate::hashers::Field($field)).hash_field($state);)*
    }};
}

/// Implements `Hash`, which the renderer uses as the key of cached pixels, so a value that is
/// missing in it makes the renderer draw an old frame.
///
/// The value is taken apart without `..`: a new field or variant does not compile until it is
/// added here. A field that does not change the pixels goes into `skip`, with the reason.
/// Use `#[derive(Hash)]` where every field implements `Hash`.
///
/// ```ignore
/// impl_hash!(struct Pattern { id, transform, rect } skip { units });
/// impl_hash!(enum Kind { Matrix(values), Linear { slope, intercept }, Identity });
/// ```
macro_rules! impl_hash {
    (struct $name:ident { $($field:ident),* $(,)? } $(skip { $($(#[$attr:meta])* $skipped:ident),* $(,)? })?) => {
        impl std::hash::Hash for $name {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                let Self { $($field,)* $($($(#[$attr])* $skipped: _,)*)? } = self;
                $crate::hashers::hash_fields!(state, $($field),*);
            }
        }
    };
    (enum $name:ident { $($variant:ident $(($($item:ident),*))? $({ $($field:ident),* })?),* $(,)? }) => {
        impl std::hash::Hash for $name {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                std::mem::discriminant(self).hash(state);
                match self {
                    $(Self::$variant $(($($item),*))? $({ $($field),* })? => {
                        $crate::hashers::hash_fields!(state, $($($item,)*)? $($($field,)*)?);
                    })*
                }
            }
        }
    };
}

pub(crate) use {hash_fields, impl_hash};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{ColorMatrixKind, TransferFunction};
    use crate::PositiveF32;

    fn hash(value: &impl Hash) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn variants_with_equal_values_differ() {
        let saturate = ColorMatrixKind::Saturate(PositiveF32::new(0.5).unwrap());
        let rotate = ColorMatrixKind::HueRotate(0.5);
        let matrix = ColorMatrixKind::Matrix(vec![0.5]);
        assert_ne!(hash(&saturate), hash(&rotate));
        assert_ne!(hash(&rotate), hash(&matrix));

        let table = TransferFunction::Table(vec![0.0, 1.0]);
        let discrete = TransferFunction::Discrete(vec![0.0, 1.0]);
        assert_ne!(hash(&table), hash(&discrete));
        assert_eq!(hash(&table), hash(&table.clone()));
    }
}
