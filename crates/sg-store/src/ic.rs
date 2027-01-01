//! Inline-cache fast paths and planning helpers for [`HeapStore`].
#![forbid(unsafe_code)]

use crate::{attrs, handle, oom, pack_tag, property_key, vm_key, HeapStore, A, B, EXTRA, FIXED, INLINE, PROTO, SCRIPT};
use sg_heap::{PropRead, PropReadResult, PropWrite, TypedElemAccess};
use sg_object::{object, Attributes, Root, SlotIndex};
use sg_value::Value;
use sg_vm::{
    names, Attrs, Class, Key, OutOfMemory, Own, PlainDescriptor, PropIc, Store, Word, IC_ARRAY_LENGTH, IC_ELEM_DENSE,
    IC_ELEM_TYPED, IC_FLAG_OVERFLOW, IC_FLAG_WRITABLE, IC_KEYED_OWN_INLINE, IC_KEYED_OWN_OVERFLOW, IC_OWN_INLINE,
    IC_OWN_OVERFLOW, IC_PROTO_DATA, IC_PROTO_GETTER, IC_PROTO_MISSING, IC_PROTO_SETTER, IC_STRING_LENGTH,
    IC_STRING_PROTO_DATA, IC_TRANSITION_INLINE, IC_TRANSITION_OVERFLOW,
};
use std::cell::Cell;

/// Maximum prototype chain depth cached by `IC_PROTO_DATA`, `IC_PROTO_GETTER`, and `IC_TRANSITION_*`.
const MAX_PROTO_HOPS: u8 = 15;

pub(crate) const OVERFLOW_SLOT: u32 = INLINE as u32;
pub(crate) const ELEMENTS_SLOT: u32 = INLINE as u32 + 1;
pub(crate) const PROTO_SLOT: u32 = INLINE as u32 + 2 + PROTO;
pub(crate) const ARRAY_LENGTH_SLOT: u32 = INLINE as u32 + 2 + A;
pub(crate) const ARRAY_LENGTH_WRITABLE_SLOT: u32 = INLINE as u32 + 2 + B;
pub(crate) const FN_ENV_SLOT: u32 = INLINE as u32 + 2 + B;
const TYPED_BYTES_SLOT: u32 = EXTRA + FIXED + sg_vm::typed::slots::BYTES as u32;
const TYPED_OFFSET_SLOT: u32 = EXTRA + FIXED + sg_vm::typed::slots::OFFSET as u32;
const TYPED_LENGTH_SLOT: u32 = EXTRA + FIXED + sg_vm::typed::slots::LENGTH as u32;

const _: () = assert!(
    TYPED_BYTES_SLOT == 11 && TYPED_OFFSET_SLOT == 13 && TYPED_LENGTH_SLOT == 14
);

#[inline(always)]
fn numeric_typed_shift(class: Class) -> Option<u32> {
    match class {
        Class::Uint8Array | Class::Int8Array | Class::Uint8ClampedArray => Some(0),
        Class::Uint16Array | Class::Int16Array | Class::Float16Array => Some(1),
        Class::Uint32Array | Class::Int32Array | Class::Float32Array => Some(2),
        Class::Float64Array => Some(3),
        _ => None,
    }
}

#[inline(always)]
fn slot_count(v: Value) -> Option<u64> {
    if let Some(i) = v.as_int32() {
        u64::try_from(i).ok()
    } else if let Some(d) = v.as_f64() {
        (d >= 0.0 && d.is_finite()).then_some(d as u64)
    } else {
        None
    }
}

#[inline(always)]
fn decode_typed_element(class: Class, raw: [u8; 8]) -> Value {
    match class {
        Class::Uint8Array | Class::Uint8ClampedArray => Value::int32(i32::from(raw[0])),
        Class::Int8Array => Value::int32(i32::from(raw[0] as i8)),
        Class::Uint16Array => Value::int32(i32::from(u16::from_le_bytes([raw[0], raw[1]]))),
        Class::Int16Array => Value::int32(i32::from(i16::from_le_bytes([raw[0], raw[1]]))),
        Class::Uint32Array => Value::number(f64::from(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))),
        Class::Int32Array => Value::int32(i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])),
        Class::Float16Array => {
            let d = sg_vm::typed::from_half(u16::from_le_bytes([raw[0], raw[1]]));
            Value::number(if d.is_nan() { f64::NAN } else { d })
        }
        Class::Float32Array => {
            let d = f64::from(f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]));
            Value::number(if d.is_nan() { f64::NAN } else { d })
        }
        Class::Float64Array => {
            let d = f64::from_le_bytes(raw);
            Value::number(if d.is_nan() { f64::NAN } else { d })
        }
        _ => Value::hole(),
    }
}

#[inline(always)]
fn encode_typed_element(class: Class, value: Value) -> Option<(u32, [u8; 8])> {
    let shift = numeric_typed_shift(class)?;
    let mut raw = [0u8; 8];
    if let Some(i) = value.as_int32() {
        match class {
            Class::Uint8Array | Class::Int8Array => raw[0] = i as u8,
            Class::Uint8ClampedArray => raw[0] = i.clamp(0, 255) as u8,
            Class::Uint16Array | Class::Int16Array => raw[..2].copy_from_slice(&(i as u16).to_le_bytes()),
            Class::Uint32Array | Class::Int32Array => raw[..4].copy_from_slice(&i.to_le_bytes()),
            Class::Float16Array => raw[..2].copy_from_slice(&sg_vm::typed::to_half(f64::from(i)).to_le_bytes()),
            Class::Float32Array => raw[..4].copy_from_slice(&(i as f32).to_le_bytes()),
            Class::Float64Array => raw.copy_from_slice(&f64::from(i).to_le_bytes()),
            _ => return None,
        }
        return Some((shift, raw));
    }
    let d = match value.kind() {
        sg_value::Kind::Double => value.as_f64()?,
        sg_value::Kind::Bool => {
            if value.as_bool() == Some(true) {
                1.0
            } else {
                0.0
            }
        }
        sg_value::Kind::Null => 0.0,
        sg_value::Kind::Undefined => f64::NAN,
        _ => return None,
    };
    match class {
        Class::Uint8Array | Class::Int8Array => raw[0] = sg_vm::to_int32(d) as u8,
        Class::Uint8ClampedArray => raw[0] = d.round_ties_even() as u8,
        Class::Uint16Array | Class::Int16Array => raw[..2].copy_from_slice(&(sg_vm::to_int32(d) as u16).to_le_bytes()),
        Class::Uint32Array | Class::Int32Array => raw[..4].copy_from_slice(&sg_vm::to_int32(d).to_le_bytes()),
        Class::Float16Array => raw[..2].copy_from_slice(&sg_vm::typed::to_half(d).to_le_bytes()),
        Class::Float32Array => raw[..4].copy_from_slice(&(if d.is_nan() { f32::NAN } else { d as f32 }).to_le_bytes()),
        Class::Float64Array => raw.copy_from_slice(&(if d.is_nan() { f64::NAN } else { d }).to_le_bytes()),
        _ => return None,
    }
    Some((shift, raw))
}

#[inline(always)]
fn class_of_word(word: u64) -> Option<Class> {
    Class::from_u8(((word >> object::CLASS_AT) & object::CLASS_MASK) as u8)
}

#[inline(always)]
fn is_ic_class(c: Class) -> bool {
    !matches!(c, Class::Proxy | Class::Global | Class::String | Class::Arguments | Class::Namespace)
        && c.element_size().is_none()
}

#[inline(always)]
fn elem_len_of(v: Value) -> Option<u32> {
    v.as_int32().and_then(|n| u32::try_from(n).ok())
}

enum OwnMeta {
    ArrayLength,
    Prop(Attrs),
}

impl HeapStore {
    /// Ensures `proto_obj` has a verified `ProtoId` encoded in its `Shape` and `PROTO_HOLDER` set
    /// in its header, returning its (possibly updated) `ShapeId` bits.
    /// Leaf instances keep `Root::proto = None` so all DOM element types share one monomorphic own shape,
    /// while verified prototypes encode `ProtoId(1)` for `null` or `ProtoId(ident + 2)` for an object
    /// prototype (so all 30+ HTML tag prototypes inheriting `HTMLElement.prototype` share ONE `p1_shape`).
    fn ensure_proto_shape(&self, proto_obj: Value, shapes: &mut sg_object::ShapeTable) -> Option<u32> {
        let word = self.heap.shape_of(proto_obj)?;
        let id = sg_object::ShapeId::from_bits(word as u32)?;
        if shapes.is_dictionary(id) || !class_of_word(word).is_some_and(is_ic_class) {
            return None;
        }
        self.heap.mark_proto_holder(proto_obj);
        if let Some(existing) = shapes.proto(id) {
            return (existing.0 != 0).then_some(id.to_bits());
        }
        let next = self.heap.read_slot(proto_obj, PROTO_SLOT)?;
        let pid = if next.kind() != sg_value::Kind::Object {
            sg_object::ProtoId(1)
        } else {
            let next_word = self.heap.shape_of(next)?;
            let ident = (next_word >> 40) as u32;
            let ident = if ident != 0 {
                if self.identity_wrapped.get() {
                    return None;
                }
                ident
            } else {
                if self.identity_wrapped.get() || self.identity.get() >= 0xFF_FFF0 {
                    self.identity_wrapped.set(true);
                    return None;
                }
                let next_ident = self.identity.get() + 1;
                self.identity.set(next_ident);
                self.heap.set_shape_of(next, next_word | (u64::from(next_ident) << 40));
                next_ident
            };
            sg_object::ProtoId(ident + 2)
        };
        let next_id = shapes.set_proto(id, Some(pid));
        let new_word = (word & !u64::from(u32::MAX)) | u64::from(next_id.to_bits());
        self.heap.set_shape_of(proto_obj, new_word);
        Some(next_id.to_bits())
    }

    #[inline]
    pub(crate) fn bump_shape_epoch_if_proto(&self, object: Value) {
        if self.heap.is_proto_holder(object) {
            self.meta.shape_epoch.set(self.meta.shape_epoch.get() + 1);
        }
    }

    pub(crate) fn set_proto_impl(&self, object: Value, proto: Value) {
        self.set_fixed(object, PROTO, proto);
        if self.heap.is_proto_holder(object) {
            if let Some(word) = self.heap.shape_of(object) {
                if let Some(id) = sg_object::ShapeId::from_bits(word as u32) {
                    let mut shapes = self.shapes.borrow_mut();
                    if shapes.proto(id).is_some() {
                        let next = shapes.set_proto(id, None);
                        let new_word = (word & !u64::from(u32::MAX)) | u64::from(next.to_bits());
                        self.heap.set_shape_of(object, new_word);
                    }
                }
            }
            self.meta.shape_epoch.set(self.meta.shape_epoch.get() + 1);
        }
    }

    #[inline]
    pub(crate) fn own_impl(&self, object: Value, key: Key) -> Option<Own<Value>> {
        let dense_index = match key {
            Key::Index(i) => Some(i),
            _ => None,
        };
        let mut is_global_name = false;
        let res = self.heap.read_object_prop(
            object,
            OVERFLOW_SLOT,
            ELEMENTS_SLOT,
            dense_index,
            Value::hole(),
            elem_len_of,
            |shape_word| {
                let class = class_of_word(shape_word);
                if class == Some(Class::Global) && matches!(key, Key::Name(_)) {
                    is_global_name = true;
                    return PropRead::None;
                }
                if class == Some(Class::Array) && key == names::LENGTH {
                    return PropRead::Pair(OwnMeta::ArrayLength, ARRAY_LENGTH_SLOT, ARRAY_LENGTH_WRITABLE_SLOT);
                }
                let Some(id) = sg_object::ShapeId::from_bits(shape_word as u32) else {
                    return PropRead::None;
                };
                let shapes = self.shapes.borrow();
                let Some(prop) = shapes.lookup(id, property_key(key)) else {
                    return PropRead::None;
                };
                let meta = OwnMeta::Prop(attrs(prop.attributes));
                if prop.attributes.contains(Attributes::ACCESSOR) {
                    match prop.slot.as_inline() {
                        Some(s) => PropRead::AccessorInline(meta, u32::from(s)),
                        None => match prop.slot.as_overflow() {
                            Some(s) => PropRead::AccessorOverflow(meta, s),
                            None => PropRead::None,
                        },
                    }
                } else {
                    match prop.slot.as_inline() {
                        Some(s) => PropRead::Inline(meta, u32::from(s)),
                        None => match prop.slot.as_overflow() {
                            Some(s) => PropRead::Overflow(meta, s),
                            None => PropRead::None,
                        },
                    }
                }
            },
        );
        match res {
            Some(PropReadResult::Dense(value)) => {
                Some(Own { attrs: Attrs::DATA, value, setter: Value::undefined() })
            }
            Some(PropReadResult::Prop(OwnMeta::ArrayLength, value, writable)) => {
                let attrs = if writable.as_bool() != Some(false) { Attrs::WRITABLE } else { Attrs::NONE };
                Some(Own { attrs, value, setter: Value::undefined() })
            }
            Some(PropReadResult::Prop(OwnMeta::Prop(attrs), value, setter)) => Some(Own { attrs, value, setter }),
            None if is_global_name => {
                let Key::Name(atom) = key else { return None };
                let realm = self.global_realm(object);
                if self.is_live_realm(realm) {
                    let number = *self.global_numbers.borrow().get(&atom)?;
                    return self.with_realm_globals(realm, |globals| {
                        let g = globals.get(number as usize)?;
                        g.present.then_some(Own { attrs: g.attrs, value: g.value, setter: g.setter })
                    })?;
                }
                let shapes = self.shapes.borrow();
                let own = self.with(object, |scope, object| object::get(scope, &shapes, object, property_key(key)))?;
                Some(Own { attrs: attrs(own.attributes), value: own.value, setter: own.setter })
            }
            None => None,
        }
    }

    #[inline]
    pub(crate) fn put_impl(&self, object: Value, key: Key, value: Value) {
        let dense_index = match key {
            Key::Index(i) => Some(i),
            _ => None,
        };
        let mut is_global_name = false;
        let wrote = self.heap.write_object_prop(
            object,
            OVERFLOW_SLOT,
            ELEMENTS_SLOT,
            dense_index,
            Value::hole(),
            value,
            elem_len_of,
            |shape_word| {
                if class_of_word(shape_word) == Some(Class::Global) && matches!(key, Key::Name(_)) {
                    is_global_name = true;
                    return PropWrite::None;
                }
                let id = sg_object::ShapeId::from_bits(shape_word as u32).expect("an object with a shape");
                let shapes = self.shapes.borrow();
                let prop = shapes.lookup(id, property_key(key)).expect("the object has the property");
                assert!(!prop.attributes.contains(Attributes::ACCESSOR), "a data property");
                match prop.slot.as_inline() {
                    Some(s) => PropWrite::Inline(u32::from(s)),
                    None => PropWrite::Overflow(prop.slot.as_overflow().expect("inline or overflow")),
                }
            },
        );
        if wrote {
            return;
        }
        if is_global_name {
            if let Key::Name(atom) = key {
                let realm = self.global_realm(object);
                if self.is_live_realm(realm) {
                    let number = self.global(atom) as usize;
                    let updated = self.with_realm_globals_mut(realm, |globals| {
                        if let Some(g) = globals.get_mut(number) {
                            g.value = value;
                            true
                        } else {
                            false
                        }
                    });
                    if updated == Some(true) {
                        self.note_young_global(realm, number as u32, value);
                    }
                    return;
                }
            }
        }
        let shapes = self.shapes.borrow();
        self.with(object, |scope, object| {
            let value = crate::handle(scope, value);
            object::put(scope, &shapes, object, property_key(key), value);
        });
    }

    pub(crate) fn with_elements_impl<R>(&self, object: Value, f: impl FnOnce(&[Value]) -> R) -> Option<R> {
        self.heap.lend_dense_elements(
            object,
            object::OBJECT_KIND,
            ELEMENTS_SLOT,
            elem_len_of,
            |raw| class_of_word(raw).is_some_and(Class::stores_its_indices),
            f,
        )
    }

    pub(crate) fn with_dense_arguments_impl<R>(&self, object: Value, f: impl FnOnce(&[Value]) -> R) -> Option<R> {
        if self.slot(object, 1).kind() != sg_value::Kind::Undefined {
            return None;
        }
        self.heap.lend_dense_elements(
            object,
            object::OBJECT_KIND,
            ELEMENTS_SLOT,
            elem_len_of,
            |raw| class_of_word(raw) == Some(Class::Arguments),
            f,
        )
    }

    #[inline]
    pub(crate) fn object_shape_impl(&self, object: Value) -> u32 {
        if object.kind() != sg_value::Kind::Object {
            return 0;
        }
        self.heap.shape_of(object).map_or(0, |w| w as u32)
    }

    #[inline]
    pub(crate) fn env_get_impl(&self, env: Value, depth: u8, slot: u16) -> Value {
        if let Some(v) = self.heap.env_get_fast(env, crate::ENV_KIND, object::OBJECT_KIND, FN_ENV_SLOT, depth, u32::from(slot)) {
            return v;
        }
        self.with(env, |scope, env| {
            let at = self.env_at(scope, env, depth);
            scope.peek(at, u32::from(slot) + 1)
        })
    }

    #[inline]
    pub(crate) fn env_set_impl(&self, env: Value, depth: u8, slot: u16, value: Value) {
        if self.heap.env_set_fast(env, crate::ENV_KIND, object::OBJECT_KIND, FN_ENV_SLOT, depth, u32::from(slot), value) {
            return;
        }
        self.with(env, |scope, env| {
            let at = self.env_at(scope, env, depth);
            scope.store(at, u32::from(slot) + 1, crate::handle(scope, value));
        });
    }

    #[inline]
    pub(crate) fn ic_get_impl(&self, object: Value, ic: PropIc) -> Option<Value> {
        match ic.kind {
            IC_OWN_INLINE => self.heap.read_slot_if_shape(object, ic.shape, ic.slot),
            IC_OWN_OVERFLOW => self.heap.read_overflow_if_shape(object, ic.shape, OVERFLOW_SLOT, ic.slot),
            IC_ARRAY_LENGTH => self.heap.read_slot_if_shape(object, ic.shape, ARRAY_LENGTH_SLOT),
            IC_PROTO_DATA => {
                let ov = (ic.flags & IC_FLAG_OVERFLOW != 0).then_some(OVERFLOW_SLOT);
                self.heap.read_proto_if_shape(object, ic.shape, PROTO_SLOT, ic.p1_shape, ic.hops, ic.slot, ov, None)
            }
            IC_PROTO_GETTER => {
                let ov = (ic.flags & IC_FLAG_OVERFLOW != 0).then_some(OVERFLOW_SLOT);
                self.heap.read_proto_if_shape(object, ic.shape, PROTO_SLOT, ic.p1_shape, ic.hops, ic.slot, ov, Some(0))
            }
            IC_PROTO_SETTER => {
                let ov = (ic.flags & IC_FLAG_OVERFLOW != 0).then_some(OVERFLOW_SLOT);
                self.heap.read_proto_if_shape(object, ic.shape, PROTO_SLOT, ic.p1_shape, ic.hops, ic.slot, ov, Some(1))
            }
            IC_PROTO_MISSING => self
                .heap
                .check_proto_missing_if_shape(object, ic.shape, PROTO_SLOT, ic.p1_shape)
                .then_some(Value::undefined()),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ic_get_string_impl(&self, string: Value, string_proto: Value, ic: PropIc) -> Option<Value> {
        match ic.kind {
            IC_STRING_LENGTH => {
                let len = self.heap.read_data(string, 0)? as u32;
                Some(Value::number(f64::from(len)))
            }
            IC_STRING_PROTO_DATA => {
                let ov = (ic.flags & IC_FLAG_OVERFLOW != 0).then_some(OVERFLOW_SLOT);
                self.heap
                    .read_proto_if_shape(string_proto, ic.shape, PROTO_SLOT, ic.p1_shape, ic.hops, ic.slot, ov, None)
            }
            _ => None,
        }
    }

    pub(crate) fn ic_plan_string_get_impl(&self, string_proto: Value, key: Key) -> Option<PropIc> {
        if matches!(key, Key::Index(_) | Key::Private(_)) {
            return None;
        }
        if key == names::LENGTH {
            return Some(PropIc {
                shape: 1,
                p1_shape: 0,
                to_shape: 0,
                slot: 0,
                kind: IC_STRING_LENGTH,
                flags: 0,
                hops: 0,
                _pad: 0,
            });
        }
        if string_proto.kind() != sg_value::Kind::Object {
            return None;
        }
        let mut shapes = self.shapes.borrow_mut();
        let sp_bits = self.ensure_proto_shape(string_proto, &mut shapes)?;
        let sp_id = sg_object::ShapeId::from_bits(sp_bits)?;
        let pkey = property_key(key);
        if let Some(prop) = shapes.lookup(sp_id, pkey) {
            if prop.attributes.contains(Attributes::ACCESSOR) {
                return None;
            }
            let (slot, flags) = match prop.slot.as_inline() {
                Some(s) => (u32::from(s), 0),
                None => (prop.slot.as_overflow()?, IC_FLAG_OVERFLOW),
            };
            return Some(PropIc {
                shape: sp_bits,
                p1_shape: 0,
                to_shape: 0,
                slot,
                kind: IC_STRING_PROTO_DATA,
                flags,
                hops: 0,
                _pad: 0,
            });
        }
        let next = self.heap.read_slot(string_proto, PROTO_SLOT)?;
        if next.kind() != sg_value::Kind::Object {
            return None;
        }
        let next_bits = self.ensure_proto_shape(next, &mut shapes)?;
        let next_id = sg_object::ShapeId::from_bits(next_bits)?;
        let prop = shapes.lookup(next_id, pkey)?;
        if prop.attributes.contains(Attributes::ACCESSOR) {
            return None;
        }
        let (slot, flags) = match prop.slot.as_inline() {
            Some(s) => (u32::from(s), 0),
            None => (prop.slot.as_overflow()?, IC_FLAG_OVERFLOW),
        };
        Some(PropIc {
            shape: sp_bits,
            p1_shape: next_bits,
            to_shape: 0,
            slot,
            kind: IC_STRING_PROTO_DATA,
            flags,
            hops: 1,
            _pad: 0,
        })
    }

    #[inline]
    pub(crate) fn ic_set_impl(&self, object: Value, ic: PropIc, value: Value) -> bool {
        match ic.kind {
            IC_OWN_INLINE if ic.flags & IC_FLAG_WRITABLE != 0 => {
                self.heap.write_slot_if_shape(object, ic.shape, ic.slot, value)
            }
            IC_OWN_OVERFLOW if ic.flags & IC_FLAG_WRITABLE != 0 => {
                self.heap.write_overflow_if_shape(object, ic.shape, OVERFLOW_SLOT, ic.slot, value)
            }
            IC_TRANSITION_INLINE => self.heap.transition_inline_if_shape(
                object,
                ic.shape,
                PROTO_SLOT,
                ic.p1_shape,
                ic.to_shape,
                ic.slot,
                value,
                true,
            ),
            IC_TRANSITION_OVERFLOW => self.heap.transition_overflow_if_shape(
                object,
                ic.shape,
                OVERFLOW_SLOT,
                PROTO_SLOT,
                ic.p1_shape,
                ic.to_shape,
                ic.slot,
                value,
                true,
            ),
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn ic_define_impl(&self, object: Value, ic: PropIc, value: Value) -> bool {
        match ic.kind {
            IC_OWN_INLINE => self.heap.write_slot_if_shape(object, ic.shape, ic.slot, value),
            IC_OWN_OVERFLOW => self.heap.write_overflow_if_shape(object, ic.shape, OVERFLOW_SLOT, ic.slot, value),
            IC_TRANSITION_INLINE => self.heap.transition_inline_if_shape(
                object,
                ic.shape,
                PROTO_SLOT,
                0,
                ic.to_shape,
                ic.slot,
                value,
                false,
            ),
            IC_TRANSITION_OVERFLOW => self.heap.transition_overflow_if_shape(
                object,
                ic.shape,
                OVERFLOW_SLOT,
                PROTO_SLOT,
                0,
                ic.to_shape,
                ic.slot,
                value,
                false,
            ),
            _ => false,
        }
    }

    pub(crate) fn ic_plan_get_impl(&self, object: Value, key: Key) -> Option<PropIc> {
        if object.kind() != sg_value::Kind::Object || matches!(key, Key::Index(_) | Key::Private(_)) {
            return None;
        }
        let shape_word = self.heap.shape_of(object)?;
        let shape_bits = shape_word as u32;
        let shape_id = sg_object::ShapeId::from_bits(shape_bits)?;
        let mut shapes = self.shapes.borrow_mut();
        if shapes.is_dictionary(shape_id) {
            return None;
        }
        let class = class_of_word(shape_word)?;
        if !is_ic_class(class) {
            return None;
        }
        if class == Class::Array && key == names::LENGTH {
            return Some(PropIc {
                shape: shape_bits,
                p1_shape: 0,
                to_shape: 0,
                slot: ARRAY_LENGTH_SLOT,
                kind: IC_ARRAY_LENGTH,
                flags: 0,
                hops: 0,
                _pad: 0,
            });
        }
        let pkey = property_key(key);
        if let Some(prop) = shapes.lookup(shape_id, pkey) {
            if prop.attributes.contains(Attributes::ACCESSOR) {
                let (slot, flags) = match prop.slot.as_inline() {
                    Some(s) => (u32::from(s), 0),
                    None => (prop.slot.as_overflow()?, IC_FLAG_OVERFLOW),
                };
                return Some(PropIc {
                    shape: shape_bits,
                    p1_shape: 0,
                    to_shape: 0,
                    slot,
                    kind: IC_PROTO_GETTER,
                    flags,
                    hops: 0,
                    _pad: 0,
                });
            }
            let flags = if prop.attributes.contains(Attributes::WRITABLE) { IC_FLAG_WRITABLE } else { 0 };
            return Some(match prop.slot.as_inline() {
                Some(slot) => PropIc {
                    shape: shape_bits,
                    p1_shape: 0,
                    to_shape: 0,
                    slot: u32::from(slot),
                    kind: IC_OWN_INLINE,
                    flags,
                    hops: 0,
                    _pad: 0,
                },
                None => PropIc {
                    shape: shape_bits,
                    p1_shape: 0,
                    to_shape: 0,
                    slot: prop.slot.as_overflow()?,
                    kind: IC_OWN_OVERFLOW,
                    flags,
                    hops: 0,
                    _pad: 0,
                },
            });
        }
        self.plan_proto_get(object, shape_bits, &mut shapes, pkey)
    }

    fn plan_proto_get(
        &self,
        object: Value,
        shape_bits: u32,
        shapes: &mut sg_object::ShapeTable,
        pkey: sg_object::PropertyKey,
    ) -> Option<PropIc> {
        let mut cur = object;
        let mut p1_shape = 0u32;
        for hops in 1..=MAX_PROTO_HOPS {
            let next = self.heap.read_slot(cur, PROTO_SLOT)?;
            if next.kind() != sg_value::Kind::Object {
                return (p1_shape != 0).then_some(PropIc {
                    shape: shape_bits,
                    p1_shape,
                    to_shape: 0,
                    slot: 0,
                    kind: IC_PROTO_MISSING,
                    flags: 0,
                    hops: 0,
                    _pad: 0,
                });
            }
            let next_bits = self.ensure_proto_shape(next, shapes)?;
            if hops == 1 {
                p1_shape = next_bits;
            }
            let next_id = sg_object::ShapeId::from_bits(next_bits)?;
            if let Some(prop) = shapes.lookup(next_id, pkey) {
                let (slot, flags) = match prop.slot.as_inline() {
                    Some(s) => (u32::from(s), 0),
                    None => (prop.slot.as_overflow()?, IC_FLAG_OVERFLOW),
                };
                let kind = if prop.attributes.contains(Attributes::ACCESSOR) {
                    IC_PROTO_GETTER
                } else {
                    IC_PROTO_DATA
                };
                return Some(PropIc {
                    shape: shape_bits,
                    p1_shape,
                    to_shape: 0,
                    slot,
                    kind,
                    flags,
                    hops,
                    _pad: 0,
                });
            }
            cur = next;
        }
        let tail = self.heap.read_slot(cur, PROTO_SLOT)?;
        (p1_shape != 0 && tail.kind() != sg_value::Kind::Object).then_some(PropIc {
            shape: shape_bits,
            p1_shape,
            to_shape: 0,
            slot: 0,
            kind: IC_PROTO_MISSING,
            flags: 0,
            hops: 0,
            _pad: 0,
        })
    }

    pub(crate) fn ic_plan_set_impl(&self, object: Value, from_shape: u32, key: Key) -> Option<PropIc> {
        if object.kind() != sg_value::Kind::Object || matches!(key, Key::Index(_) | Key::Private(_)) {
            return None;
        }
        let to_word = self.heap.shape_of(object)?;
        let to_bits = to_word as u32;
        let to_id = sg_object::ShapeId::from_bits(to_bits)?;
        let mut shapes = self.shapes.borrow_mut();
        if shapes.is_dictionary(to_id) {
            return None;
        }
        let class = class_of_word(to_word)?;
        if !is_ic_class(class) || (class == Class::Array && key == names::LENGTH) {
            return None;
        }
        let pkey = property_key(key);
        let Some(prop) = shapes.lookup(to_id, pkey) else {
            return (to_bits == from_shape)
                .then(|| self.plan_proto_setter(object, to_bits, &mut shapes, pkey))
                .flatten();
        };
        if prop.attributes.contains(Attributes::ACCESSOR) {
            if to_bits != from_shape {
                return None;
            }
            let (slot, flags) = match prop.slot.as_inline() {
                Some(s) => (u32::from(s), 0),
                None => (prop.slot.as_overflow()?, IC_FLAG_OVERFLOW),
            };
            return Some(PropIc {
                shape: to_bits,
                p1_shape: 0,
                to_shape: 0,
                slot,
                kind: IC_PROTO_SETTER,
                flags,
                hops: 0,
                _pad: 0,
            });
        }
        if !prop.attributes.contains(Attributes::WRITABLE) {
            return None;
        }
        if to_bits == from_shape {
            return Some(match prop.slot.as_inline() {
                Some(slot) => PropIc {
                    shape: to_bits,
                    p1_shape: 0,
                    to_shape: 0,
                    slot: u32::from(slot),
                    kind: IC_OWN_INLINE,
                    flags: IC_FLAG_WRITABLE,
                    hops: 0,
                    _pad: 0,
                },
                None => PropIc {
                    shape: to_bits,
                    p1_shape: 0,
                    to_shape: 0,
                    slot: prop.slot.as_overflow()?,
                    kind: IC_OWN_OVERFLOW,
                    flags: IC_FLAG_WRITABLE,
                    hops: 0,
                    _pad: 0,
                },
            });
        }
        if self.heap.is_proto_holder(object) {
            return None;
        }
        let (slot, kind) = match prop.slot.as_inline() {
            Some(s) => (u32::from(s), IC_TRANSITION_INLINE),
            None => (prop.slot.as_overflow()?, IC_TRANSITION_OVERFLOW),
        };
        let from_id = sg_object::ShapeId::from_bits(from_shape)?;
        if shapes.is_dictionary(from_id)
            || !shapes.is_extensible(from_id)
            || !Class::from_u8(shapes.class(from_id)).is_some_and(is_ic_class)
            || shapes.lookup(from_id, pkey).is_some()
            || shapes.property_count(to_id) != shapes.property_count(from_id) + 1
        {
            return None;
        }
        let p1_shape = self.plan_transition_protos(object, &mut shapes, pkey)?;
        Some(PropIc {
            shape: from_shape,
            p1_shape,
            to_shape: to_bits,
            slot,
            kind,
            flags: IC_FLAG_WRITABLE,
            hops: 0,
            _pad: 0,
        })
    }

    fn plan_transition_protos(
        &self,
        object: Value,
        shapes: &mut sg_object::ShapeTable,
        pkey: sg_object::PropertyKey,
    ) -> Option<u32> {
        let mut cur = object;
        let mut p1_shape = 0u32;
        for hops in 1..=MAX_PROTO_HOPS {
            let next = self.heap.read_slot(cur, PROTO_SLOT)?;
            if next.kind() != sg_value::Kind::Object {
                return Some(p1_shape);
            }
            let next_bits = self.ensure_proto_shape(next, shapes)?;
            if hops == 1 {
                p1_shape = next_bits;
            }
            let next_id = sg_object::ShapeId::from_bits(next_bits)?;
            if shapes.lookup(next_id, pkey).is_some() {
                return None;
            }
            cur = next;
        }
        let tail = self.heap.read_slot(cur, PROTO_SLOT)?;
        (tail.kind() != sg_value::Kind::Object).then_some(p1_shape)
    }

    fn plan_proto_setter(
        &self,
        object: Value,
        shape_bits: u32,
        shapes: &mut sg_object::ShapeTable,
        pkey: sg_object::PropertyKey,
    ) -> Option<PropIc> {
        let mut cur = object;
        let mut p1_shape = 0u32;
        for hops in 1..=MAX_PROTO_HOPS {
            let next = self.heap.read_slot(cur, PROTO_SLOT)?;
            if next.kind() != sg_value::Kind::Object {
                return None;
            }
            let next_bits = self.ensure_proto_shape(next, shapes)?;
            if hops == 1 {
                p1_shape = next_bits;
            }
            let next_id = sg_object::ShapeId::from_bits(next_bits)?;
            if let Some(prop) = shapes.lookup(next_id, pkey) {
                if !prop.attributes.contains(Attributes::ACCESSOR) {
                    return None;
                }
                let (slot, flags) = match prop.slot.as_inline() {
                    Some(s) => (u32::from(s), 0),
                    None => (prop.slot.as_overflow()?, IC_FLAG_OVERFLOW),
                };
                return Some(PropIc {
                    shape: shape_bits,
                    p1_shape,
                    to_shape: 0,
                    slot,
                    kind: IC_PROTO_SETTER,
                    flags,
                    hops,
                    _pad: 0,
                });
            }
            cur = next;
        }
        None
    }

    pub(crate) fn ic_plan_define_impl(&self, object: Value, from_shape: u32, key: Key) -> Option<PropIc> {
        if object.kind() != sg_value::Kind::Object || matches!(key, Key::Index(_) | Key::Private(_)) {
            return None;
        }
        let to_word = self.heap.shape_of(object)?;
        let to_bits = to_word as u32;
        let to_id = sg_object::ShapeId::from_bits(to_bits)?;
        let shapes = self.shapes.borrow();
        if shapes.is_dictionary(to_id) {
            return None;
        }
        let class = class_of_word(to_word)?;
        if !is_ic_class(class) || class == Class::Array {
            return None;
        }
        let pkey = property_key(key);
        let prop = shapes.lookup(to_id, pkey)?;
        if prop.attributes != Attributes::DATA {
            return None;
        }
        if to_bits == from_shape {
            let (slot, kind) = match prop.slot.as_inline() {
                Some(s) => (u32::from(s), IC_OWN_INLINE),
                None => (prop.slot.as_overflow()?, IC_OWN_OVERFLOW),
            };
            return Some(PropIc {
                shape: to_bits,
                p1_shape: 0,
                to_shape: 0,
                slot,
                kind,
                flags: IC_FLAG_WRITABLE,
                hops: 0,
                _pad: 0,
            });
        }
        if self.heap.is_proto_holder(object) {
            return None;
        }
        let from_id = sg_object::ShapeId::from_bits(from_shape)?;
        if shapes.is_dictionary(from_id)
            || !shapes.is_extensible(from_id)
            || !Class::from_u8(shapes.class(from_id)).is_some_and(|c| is_ic_class(c) && c != Class::Array)
            || shapes.lookup(from_id, pkey).is_some()
            || shapes.property_count(to_id) != shapes.property_count(from_id) + 1
        {
            return None;
        }
        let (slot, kind) = match prop.slot.as_inline() {
            Some(s) => (u32::from(s), IC_TRANSITION_INLINE),
            None => (prop.slot.as_overflow()?, IC_TRANSITION_OVERFLOW),
        };
        Some(PropIc {
            shape: from_shape,
            p1_shape: 0,
            to_shape: to_bits,
            slot,
            kind,
            flags: IC_FLAG_WRITABLE,
            hops: 0,
            _pad: 0,
        })
    }

    #[inline]
    pub(crate) fn ic_get_typed_elem_impl(&self, object: Value, index: u32) -> Option<Value> {
        match self.heap.read_typed_element_raw(
            object,
            object::OBJECT_KIND,
            TYPED_BYTES_SLOT,
            TYPED_OFFSET_SLOT,
            TYPED_LENGTH_SLOT,
            index,
            |raw| class_of_word(raw).and_then(numeric_typed_shift),
            slot_count,
            |v| v.kind() == sg_value::Kind::Undefined,
        ) {
            TypedElemAccess::Hit((shape_word, raw)) => {
                let class = class_of_word(shape_word)?;
                let v = decode_typed_element(class, raw);
                (v.kind() != sg_value::Kind::Hole).then_some(v)
            }
            TypedElemAccess::OutOfBounds => Some(Value::undefined()),
            TypedElemAccess::Fallback => None,
        }
    }

    #[inline]
    pub(crate) fn ic_set_typed_elem_impl(&self, object: Value, index: u32, value: Value) -> bool {
        match self.heap.write_typed_element_raw(
            object,
            object::OBJECT_KIND,
            TYPED_BYTES_SLOT,
            TYPED_OFFSET_SLOT,
            TYPED_LENGTH_SLOT,
            index,
            |raw| class_of_word(raw).and_then(|class| encode_typed_element(class, value)),
            slot_count,
            |v| v.kind() == sg_value::Kind::Undefined,
        ) {
            TypedElemAccess::Hit(()) | TypedElemAccess::OutOfBounds => true,
            TypedElemAccess::Fallback => false,
        }
    }

    #[inline]
    pub(crate) fn ic_get_elem_impl(&self, object: Value, index: u32) -> Option<Value> {
        if let Some(v) = self.heap.read_dense_element(
            object,
            object::OBJECT_KIND,
            ELEMENTS_SLOT,
            index,
            Value::hole(),
            elem_len_of,
            |raw| matches!(class_of_word(raw), Some(Class::Array | Class::Ordinary)),
        ) {
            return Some(v);
        }
        if sg_vm::typed_elem_ic_enabled() {
            return self.ic_get_typed_elem_impl(object, index);
        }
        None
    }

    #[inline]
    pub(crate) fn ic_set_elem_impl(&self, object: Value, index: u32, value: Value) -> bool {
        if self.heap.write_dense_element(
            object,
            object::OBJECT_KIND,
            ELEMENTS_SLOT,
            index,
            value,
            Value::hole(),
            elem_len_of,
            |raw| matches!(class_of_word(raw), Some(Class::Array | Class::Ordinary)),
        ) {
            return true;
        }
        if sg_vm::typed_elem_ic_enabled() {
            return self.ic_set_typed_elem_impl(object, index, value);
        }
        false
    }

    pub(crate) fn ic_plan_elem_impl(&self, object: Value) -> Option<PropIc> {
        if object.kind() != sg_value::Kind::Object {
            return None;
        }
        let shape_word = self.heap.shape_of(object)?;
        let class = class_of_word(shape_word)?;
        if matches!(class, Class::Array | Class::Ordinary) {
            return Some(PropIc {
                shape: shape_word as u32,
                p1_shape: 0,
                to_shape: 0,
                slot: 0,
                kind: IC_ELEM_DENSE,
                flags: 0,
                hops: 0,
                _pad: 0,
            });
        }
        if sg_vm::typed_elem_ic_enabled() && numeric_typed_shift(class).is_some() {
            return Some(PropIc {
                shape: shape_word as u32,
                p1_shape: 0,
                to_shape: 0,
                slot: 0,
                kind: IC_ELEM_TYPED,
                flags: class as u8,
                hops: 0,
                _pad: 0,
            });
        }
        None
    }

    #[inline(always)]
    pub(crate) fn script_function_tag_impl(&self, realm: u32) -> u32 {
        pack_tag(SCRIPT, realm) as u32
    }

    #[inline]
    pub(crate) fn ic_get_keyed_impl(&self, object: Value, key: Value, ic: PropIc) -> Option<Value> {
        if key.kind() != sg_value::Kind::String {
            return None;
        }
        let k_word = self.heap.shape_of(key)?;
        if k_word as u32 != ic.to_shape || (k_word >> 32) as u32 != ic.p1_shape {
            return None;
        }
        match ic.kind {
            IC_KEYED_OWN_INLINE => self.heap.read_slot_if_shape(object, ic.shape, ic.slot),
            IC_KEYED_OWN_OVERFLOW => self.heap.read_overflow_if_shape(object, ic.shape, OVERFLOW_SLOT, ic.slot),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ic_set_keyed_impl(&self, object: Value, key: Value, ic: PropIc, value: Value) -> bool {
        if ic.flags & IC_FLAG_WRITABLE == 0 || key.kind() != sg_value::Kind::String {
            return false;
        }
        let Some(k_word) = self.heap.shape_of(key) else { return false };
        if k_word as u32 != ic.to_shape || (k_word >> 32) as u32 != ic.p1_shape {
            return false;
        }
        match ic.kind {
            IC_KEYED_OWN_INLINE => self.heap.write_slot_if_shape(object, ic.shape, ic.slot, value),
            IC_KEYED_OWN_OVERFLOW => self.heap.write_overflow_if_shape(object, ic.shape, OVERFLOW_SLOT, ic.slot, value),
            _ => false,
        }
    }

    fn ic_plan_keyed_own(&self, object: Value, key: Value, require_writable: bool) -> Option<PropIc> {
        if object.kind() != sg_value::Kind::Object || key.kind() != sg_value::Kind::String {
            return None;
        }
        let k_word = self.heap.shape_of(key)?;
        let k_hi = (k_word >> 32) as u32;
        if (k_hi & 3) != 1 || u64::from(k_hi >> 2) != self.meta.atom_epoch.get() {
            return None;
        }
        let atom = k_word as u32;
        let shape_word = self.heap.shape_of(object)?;
        let shape_bits = shape_word as u32;
        let shape_id = sg_object::ShapeId::from_bits(shape_bits)?;
        let shapes = self.shapes.borrow();
        if shapes.is_dictionary(shape_id) {
            return None;
        }
        let class = class_of_word(shape_word)?;
        if !is_ic_class(class) || (class == Class::Array && Key::Name(atom) == names::LENGTH) {
            return None;
        }
        let prop = shapes.lookup(shape_id, property_key(Key::Name(atom)))?;
        if prop.attributes.contains(Attributes::ACCESSOR) {
            return None;
        }
        let writable = prop.attributes.contains(Attributes::WRITABLE);
        if require_writable && !writable {
            return None;
        }
        let flags = if writable { IC_FLAG_WRITABLE } else { 0 };
        let (slot, kind) = match prop.slot.as_inline() {
            Some(s) => (u32::from(s), IC_KEYED_OWN_INLINE),
            None => (prop.slot.as_overflow()?, IC_KEYED_OWN_OVERFLOW),
        };
        Some(PropIc {
            shape: shape_bits,
            p1_shape: k_hi,
            to_shape: atom,
            slot,
            kind,
            flags,
            hops: 0,
            _pad: 0,
        })
    }

    pub(crate) fn ic_plan_keyed_get_impl(&self, object: Value, key: Value) -> Option<PropIc> {
        self.ic_plan_keyed_own(object, key, false)
    }

    pub(crate) fn ic_plan_keyed_set_impl(&self, object: Value, key: Value) -> Option<PropIc> {
        self.ic_plan_keyed_own(object, key, true)
    }

    pub(crate) fn own_for_in_keys_impl(&self, object: Value, out: &mut Vec<(Key, bool)>) -> bool {
        let Some(shape_word) = self.heap.shape_of(object) else { return false };
        let Some(class) = class_of_word(shape_word) else { return false };
        if matches!(class, Class::Proxy | Class::String | Class::Global | Class::Namespace)
            || class.element_size().is_some()
        {
            return false;
        }
        let mut keys = Vec::new();
        {
            let shapes = self.shapes.borrow();
            self.with(object, |scope, obj| object::own_for_in_keys(scope, &shapes, obj, &mut keys));
        }
        self.count_walked(keys.len() as u64);
        if class == Class::Array {
            let indices = keys.iter().take_while(|(k, _)| k.as_index().is_some()).count();
            out.extend(keys[..indices].iter().map(|&(k, e)| (vm_key(k), e)));
            out.push((names::LENGTH, false));
            out.extend(keys[indices..].iter().map(|&(k, e)| (vm_key(k), e)));
        } else {
            out.extend(keys.into_iter().map(|(k, e)| (vm_key(k), e)));
        }
        true
    }

    /// Verifies that `obj` is an extensible non-dictionary `Class::Array` whose prototype chain
    /// has no index properties or dictionaries, caching the verified prototype identity per `shape_epoch`.
    #[inline]
    fn ensure_clean_array_fast(&self, obj: Value, shape_word: u64) -> bool {
        let Some(proto) = self.heap.read_slot(obj, PROTO_SLOT) else { return false };
        let epoch_key = self.meta.shape_epoch.get().wrapping_add(1);
        if epoch_key != 0 && self.meta.clean_array_proto_epoch.get() == epoch_key && proto.kind() == sg_value::Kind::Object {
            if let Some(pw) = self.heap.shape_of(proto) {
                let ident = (pw >> 40) as u32;
                if ident != 0 && ident == self.meta.clean_array_proto_ident.get() {
                    if (shape_word as u32) == self.meta.clean_array_shape.get() {
                        return true;
                    }
                    let shapes = self.shapes.borrow();
                    let Some(id) = sg_object::ShapeId::from_bits(shape_word as u32) else { return false };
                    return !shapes.is_dictionary(id) && shapes.is_extensible(id);
                }
            }
        }
        self.verify_and_cache_clean_array(shape_word, proto, epoch_key)
    }

    #[cold]
    #[inline(never)]
    fn verify_and_cache_clean_array(&self, shape_word: u64, proto: Value, epoch_key: u64) -> bool {
        {
            let shapes = self.shapes.borrow();
            let Some(id) = sg_object::ShapeId::from_bits(shape_word as u32) else { return false };
            if shapes.is_dictionary(id) || !shapes.is_extensible(id) {
                return false;
            }
            let mut cur = proto;
            while cur.kind() == sg_value::Kind::Object {
                let Some(cw) = self.heap.shape_of(cur) else { return false };
                if !class_of_word(cw).is_some_and(Class::stores_its_indices) {
                    return false;
                }
                let Some(cid) = sg_object::ShapeId::from_bits(cw as u32) else { return false };
                if shapes.is_dictionary(cid) || !self.has_no_dense_elements(cur) {
                    return false;
                }
                self.heap.mark_proto_holder(cur);
                cur = self.heap.read_slot(cur, PROTO_SLOT).unwrap_or(Value::null());
            }
        }
        if epoch_key != 0 && proto.kind() == sg_value::Kind::Object {
            if let Some(pw) = self.heap.shape_of(proto) {
                let mut ident = (pw >> 40) as u32;
                if ident == 0 && !self.identity_wrapped.get() {
                    if self.identity.get() < 0xFF_FFF0 {
                        let next_ident = self.identity.get() + 1;
                        self.identity.set(next_ident);
                        self.heap.set_shape_of(proto, pw | (u64::from(next_ident) << 40));
                        ident = next_ident;
                    } else {
                        self.identity_wrapped.set(true);
                    }
                }
                if ident != 0 {
                    self.meta.clean_array_proto_epoch.set(epoch_key);
                    self.meta.clean_array_proto_ident.set(ident);
                    self.meta.clean_array_shape.set(shape_word as u32);
                }
            }
        }
        true
    }

    /// Fast in-capacity append for `arr[arr.length] = val` on a clean dense `Class::Array`.
    #[inline]
    pub(crate) fn ic_append_elem_impl(&self, obj: Value, index: u32, val: Value) -> bool {
        if index >= (i32::MAX as u32) - 1 {
            return false;
        }
        let Some(shape_word) = self.heap.shape_of(obj) else { return false };
        if class_of_word(shape_word) != Some(Class::Array) {
            return false;
        }
        if index != self.length(obj) || !self.length_writable(obj) {
            return false;
        }
        if !self.ensure_clean_array_fast(obj, shape_word) {
            return false;
        }
        if !self
            .heap
            .append_dense_element(obj, ELEMENTS_SLOT, index, val, elem_len_of, elem_len_of, Value::int32)
        {
            return false;
        }
        self.set_fixed(obj, A, Value::int32((index + 1) as i32));
        self.bump_shape_epoch_if_proto(obj);
        true
    }

    /// Fast single-element `Array.prototype.push` on a clean dense `Class::Array`; returns `Some(new_len)`.
    #[inline]
    pub(crate) fn push_element_impl(
        &self,
        object: &Cell<Value>,
        value: &Cell<Value>,
    ) -> Result<Option<u32>, OutOfMemory> {
        let obj = object.get();
        let val = value.get();
        let Some(shape_word) = self.heap.shape_of(obj) else { return Ok(None) };
        if class_of_word(shape_word) != Some(Class::Array) {
            return Ok(None);
        }
        let arr_len = self.length(obj);
        if arr_len >= (i32::MAX as u32) - 1 || !self.length_writable(obj) {
            return Ok(None);
        }
        if !self.ensure_clean_array_fast(obj, shape_word) {
            return Ok(None);
        }
        if self
            .heap
            .append_dense_element(obj, ELEMENTS_SLOT, arr_len, val, elem_len_of, elem_len_of, Value::int32)
        {
            let new_len = arr_len + 1;
            self.set_fixed(obj, A, Value::int32(new_len as i32));
            self.bump_shape_epoch_if_proto(obj);
            return Ok(Some(new_len));
        }
        let added = {
            let scope = self.heap.scope();
            let target = handle(&scope, object.get());
            let v = handle(&scope, value.get());
            let shapes = self.shapes.borrow();
            object::add_element(&scope, &shapes, target, arr_len, v).map_err(oom)?
        };
        if added {
            let new_len = arr_len + 1;
            let live = object.get();
            self.set_fixed(live, A, Value::int32(new_len as i32));
            self.bump_shape_epoch_if_proto(live);
            return Ok(Some(new_len));
        }
        Ok(None)
    }

    /// Fast sequential dense `CreateDataProperty` at `index` on an unexposed plain `Class::Array`
    /// (`Array.prototype.{map,filter,slice,concat,flat}`). Only handles `index == elems_len` so
    /// sparse gaps fall back to generic `define_data`.
    #[inline]
    pub(crate) fn define_own_dense_element_impl(
        &self,
        object: &Cell<Value>,
        index: u32,
        value: &Cell<Value>,
    ) -> Result<bool, OutOfMemory> {
        let obj = object.get();
        let val = value.get();
        let Some(shape_word) = self.heap.shape_of(obj) else { return Ok(false) };
        if class_of_word(shape_word) != Some(Class::Array)
            || index >= (i32::MAX as u32) - 1
            || !self.length_writable(obj)
        {
            return Ok(false);
        }
        if self
            .heap
            .append_dense_element(obj, ELEMENTS_SLOT, index, val, elem_len_of, elem_len_of, Value::int32)
        {
            if index >= self.length(obj) {
                self.set_fixed(obj, A, Value::int32((index + 1) as i32));
            }
            return Ok(true);
        }
        let Some(id) = sg_object::ShapeId::from_bits(shape_word as u32) else { return Ok(false) };
        {
            let shapes = self.shapes.borrow();
            if shapes.is_dictionary(id) || !shapes.is_extensible(id) {
                return Ok(false);
            }
        }
        // Only take the dense grow path when `index` is the exact next dense slot.
        let dense_len = match self.heap.read_slot(obj, ELEMENTS_SLOT) {
            Some(elems) if elems.kind() == sg_value::Kind::Object => {
                match self.heap.read_slot(elems, 0).and_then(elem_len_of) {
                    Some(n) => n,
                    None => return Ok(false),
                }
            }
            _ => 0,
        };
        if index != dense_len {
            return Ok(false);
        }
        let added = {
            let scope = self.heap.scope();
            let target = handle(&scope, object.get());
            let v = handle(&scope, value.get());
            let shapes = self.shapes.borrow();
            object::add_element(&scope, &shapes, target, index, v).map_err(oom)?
        };
        if added {
            let live = object.get();
            if index >= self.length(live) {
                self.set_fixed(live, A, Value::int32((index + 1) as i32));
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Fast `Array.prototype.pop` on a dense non-dictionary `Class::Array` with writable `length`.
    #[inline]
    pub(crate) fn pop_element_impl(&self, object: &Cell<Value>) -> Option<Value> {
        let obj = object.get();
        let shape_word = self.heap.shape_of(obj)?;
        if class_of_word(shape_word) != Some(Class::Array) || !self.length_writable(obj) {
            return None;
        }
        let epoch_key = self.meta.shape_epoch.get().wrapping_add(1);
        if !(epoch_key != 0
            && self.meta.clean_array_proto_epoch.get() == epoch_key
            && (shape_word as u32) == self.meta.clean_array_shape.get())
        {
            let id = sg_object::ShapeId::from_bits(shape_word as u32)?;
            if self.shapes.borrow().is_dictionary(id) {
                return None;
            }
        }
        let arr_len = self.length(obj);
        if arr_len == 0 {
            return Some(Value::undefined());
        }
        let new_len = arr_len - 1;
        let val = self.heap.pop_dense_element(
            obj,
            ELEMENTS_SLOT,
            new_len,
            Value::hole(),
            elem_len_of,
            elem_len_of,
            Value::int32,
        )?;
        self.set_fixed(obj, A, Value::number(f64::from(new_len)));
        self.bump_shape_epoch_if_proto(obj);
        Some(val)
    }

    /// Fast-path `Store::put_element`: overwrites an existing dense element or appends/fills a dense element on an
    /// extensible `Class::Array` whose prototype chain has no index properties, updating `length` without a full
    /// property lookup or prototype-chain walk.
    #[inline]
    pub(crate) fn put_element_impl(
        &self,
        object: &Cell<Value>,
        index: u32,
        value: &Cell<Value>,
    ) -> Result<bool, OutOfMemory> {
        let obj = object.get();
        let val = value.get();
        if self.ic_set_elem_impl(obj, index, val) {
            return Ok(true);
        }
        if index >= (i32::MAX as u32) - 1 {
            return Ok(false);
        }
        let Some(shape_word) = self.heap.shape_of(obj) else { return Ok(false) };
        if class_of_word(shape_word) != Some(Class::Array) {
            return Ok(false);
        }
        let arr_len = self.length(obj);
        if index > arr_len || (index == arr_len && !self.length_writable(obj)) {
            return Ok(false);
        }
        if !self.ensure_clean_array_fast(obj, shape_word) {
            return Ok(false);
        }
        if self.heap.append_dense_element(obj, ELEMENTS_SLOT, index, val, elem_len_of, elem_len_of, Value::int32) {
            if index == arr_len {
                self.set_fixed(obj, A, Value::int32((index + 1) as i32));
            }
            self.bump_shape_epoch_if_proto(obj);
            return Ok(true);
        }
        let added = {
            let scope = self.heap.scope();
            let target = handle(&scope, object.get());
            let v = handle(&scope, value.get());
            let shapes = self.shapes.borrow();
            object::add_element(&scope, &shapes, target, index, v).map_err(oom)?
        };
        if added {
            let live = object.get();
            if index == arr_len {
                self.set_fixed(live, A, Value::int32((index + 1) as i32));
            }
            self.bump_shape_epoch_if_proto(live);
        }
        Ok(added)
    }

    #[inline(always)]
    fn has_no_dense_elements(&self, object: Value) -> bool {
        match self.heap.read_slot(object, ELEMENTS_SLOT) {
            None => true,
            Some(elems) if elems.kind() != sg_value::Kind::Object => true,
            Some(elems) => self.heap.read_slot(elems, 0).and_then(elem_len_of).unwrap_or(1) == 0,
        }
    }

    #[inline(always)]
    fn encode_slot(slot: SlotIndex) -> u32 {
        match slot.as_inline() {
            Some(i) => u32::from(i),
            None => 0x8000_0000 | slot.as_overflow().expect("inline or overflow"),
        }
    }

    #[inline(always)]
    pub(crate) fn fast_shape_bits_impl(&self, object: Value) -> u32 {
        self.heap.shape_of(object).map_or(0, |w| w as u32)
    }

    #[inline(always)]
    pub(crate) fn fast_read_slot_impl(&self, object: Value, encoded_slot: u32) -> Option<Value> {
        if encoded_slot & 0x8000_0000 == 0 {
            self.heap.read_slot(object, encoded_slot)
        } else {
            let ov = self.heap.read_slot(object, OVERFLOW_SLOT)?;
            self.heap.read_slot(ov, encoded_slot & 0x7FFF_FFFF)
        }
    }

    #[inline]
    fn array_root_word(&self) -> u64 {
        let mut word = self.cached_shapes.array_root.get();
        if word == 0 {
            let shape = self
                .shapes
                .borrow_mut()
                .root(Root { proto: None, class: Class::Array as u8, inline_slots: INLINE });
            word = u64::from(shape.to_bits()) | (u64::from(Class::Array as u8) << object::CLASS_AT);
            self.cached_shapes.array_root.set(word);
        }
        word
    }

    #[inline]
    fn alloc_nursery_packed_array(&self, proto: &Cell<Value>, values: &[Value]) -> Option<Value> {
        let len_i32 = i32::try_from(values.len()).ok()?;
        let len_val = Value::int32(len_i32);
        let word = self.array_root_word();
        let elems_val = if values.is_empty() {
            Value::undefined()
        } else {
            self.heap
                .alloc_nursery_dense_elements_values(object::SLOTS_KIND, values, len_val)?
        };
        let inits = [(ELEMENTS_SLOT, elems_val), (EXTRA + A, len_val)];
        self.heap.alloc_nursery_object_fast(
            object::OBJECT_KIND,
            EXTRA + FIXED,
            word,
            EXTRA + PROTO,
            proto.get(),
            &inits,
        )
    }

    pub(crate) fn new_atom_array_impl(&self, proto: &Cell<Value>, atoms: &[u32]) -> Result<Option<Value>, OutOfMemory> {
        let atom_table = self.roots.atoms.borrow();
        let values: Vec<Value> = atoms.iter().map(|&a| atom_table[a as usize]).collect();
        drop(atom_table);
        Ok(self.alloc_nursery_packed_array(proto, &values))
    }

    pub(crate) fn new_dense_array_from_slots_impl(
        &self,
        proto: &Cell<Value>,
        source: Value,
        slots: &[u32],
    ) -> Result<Option<Value>, OutOfMemory> {
        let mut values = Vec::with_capacity(slots.len());
        for &slot in slots {
            let Some(v) = self.fast_read_slot_impl(source, slot) else {
                return Ok(None);
            };
            values.push(v);
        }
        Ok(self.alloc_nursery_packed_array(proto, &values))
    }

    pub(crate) fn fast_for_in_atoms_impl(&self, object: Value, out_atoms: &mut Vec<u32>) -> Option<u32> {
        let shape_word = self.heap.shape_of(object)?;
        let class = class_of_word(shape_word)?;
        if !is_ic_class(class) {
            return None;
        }
        let id = sg_object::ShapeId::from_bits(shape_word as u32)?;
        if id.to_bits() > i32::MAX as u32 || !self.has_no_dense_elements(object) {
            return None;
        }
        let shapes = self.shapes.borrow();
        let enum_count = shapes.enumerable_string_count(id)?;
        let mut proto = self.heap.read_slot(object, PROTO_SLOT)?;
        let mut hops = 0u8;
        while proto.kind() == sg_value::Kind::Object {
            if hops >= MAX_PROTO_HOPS {
                return None;
            }
            hops += 1;
            let pw = self.heap.shape_of(proto)?;
            if !class_of_word(pw).is_some_and(is_ic_class) {
                return None;
            }
            let pid = sg_object::ShapeId::from_bits(pw as u32)?;
            if shapes.enumerable_string_count(pid) != Some(0) || !self.has_no_dense_elements(proto) {
                return None;
            }
            proto = self.heap.read_slot(proto, PROTO_SLOT)?;
        }
        if enum_count > 0 {
            out_atoms.reserve(enum_count as usize);
            shapes.visit_enumerable_string_atoms(id, |atom, _| out_atoms.push(atom));
        }
        self.count_walked(u64::from(enum_count));
        Some(id.to_bits())
    }

    pub(crate) fn fast_own_enum_atoms_impl(&self, object: Value, out_atoms: &mut Vec<u32>) -> bool {
        let Some(shape_word) = self.heap.shape_of(object) else { return false };
        let Some(class) = class_of_word(shape_word) else { return false };
        if !is_ic_class(class) || !self.has_no_dense_elements(object) {
            return false;
        }
        let Some(id) = sg_object::ShapeId::from_bits(shape_word as u32) else { return false };
        let shapes = self.shapes.borrow();
        let Some(enum_count) = shapes.enumerable_string_count(id) else { return false };
        if enum_count > 0 {
            out_atoms.reserve(enum_count as usize);
            shapes.visit_enumerable_string_atoms(id, |atom, _| out_atoms.push(atom));
        }
        self.count_walked(u64::from(enum_count));
        true
    }

    pub(crate) fn fast_plain_data_props_impl(&self, object: Value, out: &mut Vec<(Key, u32)>) -> Option<u32> {
        let shape_word = self.heap.shape_of(object)?;
        let class = class_of_word(shape_word)?;
        if !is_ic_class(class) || !self.has_no_dense_elements(object) {
            return None;
        }
        let id = sg_object::ShapeId::from_bits(shape_word as u32)?;
        let shapes = self.shapes.borrow();
        if !shapes.is_plain_data_strings(id) {
            return None;
        }
        let count = shapes.property_count(id);
        if count > 0 {
            out.reserve(count as usize);
            shapes.visit_enumerable_string_atoms(id, |atom, slot| {
                out.push((Key::Name(atom), Self::encode_slot(slot)));
            });
        }
        self.count_walked(u64::from(count));
        Some(id.to_bits())
    }

    pub(crate) fn fast_plain_descriptor_impl(&self, object: Value, obj_proto: Value) -> Option<PlainDescriptor<Value>> {
        let shape_word = self.heap.shape_of(object)?;
        if class_of_word(shape_word) != Some(Class::Ordinary) {
            return None;
        }
        let id = sg_object::ShapeId::from_bits(shape_word as u32)?;
        let proto = self.heap.read_slot(object, PROTO_SLOT)?;
        let shapes = self.shapes.borrow();
        if shapes.is_dictionary(id) {
            return None;
        }
        if !proto.is_nullish() {
            if proto.bits() != obj_proto.bits() {
                return None;
            }
            if !self.heap.read_slot(proto, PROTO_SLOT)?.is_nullish() {
                return None;
            }
            let pw = self.heap.shape_of(proto)?;
            let pid = sg_object::ShapeId::from_bits(pw as u32)?;
            if shapes.is_dictionary(pid) {
                return None;
            }
            if self.cached_shapes.desc_clean_proto.get() != pid.to_bits() {
                const DESC_KEYS: [Key; 6] = [
                    names::ENUMERABLE,
                    names::CONFIGURABLE,
                    names::VALUE,
                    names::WRITABLE,
                    names::GET,
                    names::SET,
                ];
                if DESC_KEYS.iter().any(|&k| shapes.lookup(pid, property_key(k)).is_some()) {
                    return None;
                }
                self.cached_shapes.desc_clean_proto.set(pid.to_bits());
            }
        }
        let mut desc = PlainDescriptor {
            enumerable: None,
            configurable: None,
            value: None,
            writable: None,
            getter: None,
            setter: None,
        };
        let mut bail = false;
        let k_enum = property_key(names::ENUMERABLE);
        let k_conf = property_key(names::CONFIGURABLE);
        let k_val = property_key(names::VALUE);
        let k_writ = property_key(names::WRITABLE);
        let k_get = property_key(names::GET);
        let k_set = property_key(names::SET);
        shapes.visit_non_dict_entries(id, |key, slot, attrs| {
            if bail {
                return;
            }
            let field = if key == k_enum {
                &mut desc.enumerable
            } else if key == k_conf {
                &mut desc.configurable
            } else if key == k_val {
                &mut desc.value
            } else if key == k_writ {
                &mut desc.writable
            } else if key == k_get {
                &mut desc.getter
            } else if key == k_set {
                &mut desc.setter
            } else {
                return;
            };
            if attrs.contains(Attributes::ACCESSOR) {
                bail = true;
                return;
            }
            match self.fast_read_slot_impl(object, Self::encode_slot(slot)) {
                Some(v) => *field = Some(v),
                None => bail = true,
            }
        });
        (!bail).then_some(desc)
    }
}
