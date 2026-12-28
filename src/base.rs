use std::future::Future;

use futures_util::future::Either;
use std::{
    borrow::Cow,
    sync::{Arc, Weak},
};

use async_graphql_value::ConstValue;

use crate::{
    ContainerType, Context, ContextSelectionSet, Error, InputValueError, InputValueResult,
    JsonWriter, Positioned, QueryPathNode, Result, ServerError, ServerResult, Value,
    parser::types::Field,
    registry::{self, Registry},
    resolver_utils::{BoxColumn, BoxFieldResult, Rows, WriteScope},
};

#[doc(hidden)]
pub trait Description {
    fn description() -> &'static str;
}

/// Used to specify the GraphQL Type name.
pub trait TypeName: Send + Sync {
    /// Returns a GraphQL type name.
    fn type_name() -> Cow<'static, str>;
}

/// Represents a GraphQL input type.
pub trait InputType: Send + Sync + Sized {
    /// The raw type used for validator.
    ///
    /// Usually it is `Self`, but the wrapper type is its internal type.
    ///
    /// For example:
    ///
    /// `i32::RawValueType` is `i32`
    /// `Option<i32>::RawValueType` is `i32`.
    type RawValueType: ?Sized;

    /// Type the name.
    fn type_name() -> Cow<'static, str>;

    /// Qualified typename.
    fn qualified_type_name() -> String {
        format!("{}!", Self::type_name())
    }

    /// Create type information in the registry and return qualified typename.
    fn create_type_info(registry: &mut registry::Registry) -> String;

    /// Where the derive macros' static tables find this type: its own table,
    /// a wrapper of another type's, or `create_type_info`.
    #[doc(hidden)]
    const TYPE_REF: registry::TypeRef = registry::TypeRef::new(&registry::TypeRefKind::Code(
        <Self as InputType>::create_type_info,
    ));

    /// Parse from `Value`. None represents undefined.
    fn parse(value: Option<Value>) -> InputValueResult<Self>;

    /// Convert to a `Value` for introspection.
    fn to_value(&self) -> Value;

    /// Get the federation fields, only for InputObject.
    #[doc(hidden)]
    fn federation_fields() -> Option<String> {
        None
    }

    /// Returns a reference to the raw value.
    fn as_raw_value(&self) -> Option<&Self::RawValueType>;
}

/// Represents a GraphQL output type.
pub trait OutputType: Send + Sync {
    /// Type the name.
    fn type_name() -> Cow<'static, str>;

    /// Qualified typename.
    fn qualified_type_name() -> String {
        format!("{}!", Self::type_name())
    }

    /// Introspection type name
    ///
    /// Is the return value of field `__typename`, the interface and union
    /// should return the current type, and the others return `Type::type_name`.
    fn introspection_type_name(&self) -> Cow<'static, str> {
        Self::type_name()
    }

    /// Create type information in the registry and return qualified typename.
    fn create_type_info(registry: &mut registry::Registry) -> String;

    /// Where the derive macros' static tables find this type: its own table,
    /// a wrapper of another type's, or `create_type_info`.
    #[doc(hidden)]
    const TYPE_REF: registry::TypeRef = registry::TypeRef::new(&registry::TypeRefKind::Code(
        <Self as OutputType>::create_type_info,
    ));

    /// Writes the value as JSON if all of it is there already, as for scalars,
    /// enums, and objects and lists of nothing else. Returns `false` when it has
    /// to wait for something, or when it is an error: then the caller takes back
    /// what was written and calls `resolve`.
    #[doc(hidden)]
    fn write_now(
        &self,
        _scope: WriteScope<'_>,
        _field: &Positioned<Field>,
        _out: &mut JsonWriter,
    ) -> bool {
        false
    }

    /// Whether this is an object with a `#[graphql(batch)]` resolver, or holds
    /// one.
    #[doc(hidden)]
    const MAY_BATCH: bool = false;

    /// Whether the query selects a field with such a resolver. `None` for a
    /// value that does not tell.
    #[doc(hidden)]
    fn batches(&self, _scope: WriteScope<'_>, _field: &Positioned<Field>) -> Option<bool> {
        Some(false)
    }

    /// Resolves the values one field has in many rows together.
    #[doc(hidden)]
    fn resolve_rows<'a>(rows: Rows<'a, Self>) -> BoxColumn<'a> {
        rows.resolve_each()
    }

    /// Resolve an output value to `async_graphql::Value`.
    ///
    /// The value, the context and the field share one lifetime, so an
    /// implementation can return another value's future directly instead of
    /// wrapping it in a state machine of its own. An `async fn` with separate
    /// lifetimes still implements it.
    fn resolve<'a>(
        &'a self,
        ctx: &'a ContextSelectionSet<'a>,
        field: &'a Positioned<Field>,
    ) -> impl Future<Output = ServerResult<Value>> + Send + 'a;
}

impl<T: OutputType + ?Sized> OutputType for &T {
    const TYPE_REF: registry::TypeRef = T::TYPE_REF;

    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn create_type_info(registry: &mut Registry) -> String {
        T::create_type_info(registry)
    }

    const MAY_BATCH: bool = T::MAY_BATCH;

    fn batches(&self, scope: WriteScope<'_>, field: &Positioned<Field>) -> Option<bool> {
        T::batches(*self, scope, field)
    }

    fn resolve_rows<'a>(rows: Rows<'a, Self>) -> BoxColumn<'a> {
        T::resolve_rows(rows.map(|value| *value))
    }

    fn write_now(
        &self,
        scope: WriteScope<'_>,
        field: &Positioned<Field>,
        out: &mut JsonWriter,
    ) -> bool {
        T::write_now(*self, scope, field, out)
    }

    // Returns the inner future rather than wrapping it in another state machine.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn resolve<'a>(
        &'a self,
        ctx: &'a ContextSelectionSet<'a>,
        field: &'a Positioned<Field>,
    ) -> impl Future<Output = ServerResult<Value>> + Send + 'a {
        T::resolve(*self, ctx, field)
    }
}

impl<T: OutputType + Sync, E: Into<Error> + Send + Sync + Clone> OutputType for Result<T, E> {
    const TYPE_REF: registry::TypeRef = T::TYPE_REF;

    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn create_type_info(registry: &mut Registry) -> String {
        T::create_type_info(registry)
    }

    fn write_now(
        &self,
        scope: WriteScope<'_>,
        field: &Positioned<Field>,
        out: &mut JsonWriter,
    ) -> bool {
        // An error goes through `resolve`, which sets its path and position.
        self.as_ref()
            .is_ok_and(|value| value.write_now(scope, field, out))
    }

    fn resolve<'a>(
        &'a self,
        ctx: &'a ContextSelectionSet<'a>,
        field: &'a Positioned<Field>,
    ) -> impl Future<Output = ServerResult<Value>> + Send + 'a {
        match self {
            Ok(value) => Either::Left(value.resolve(ctx, field)),
            Err(err) => Either::Right(std::future::ready(Err(
                ctx.set_error_path(err.clone().into().into_server_error(field.pos))
            ))),
        }
    }
}

/// A GraphQL object.
pub trait ObjectType: ContainerType {}

impl<T: ObjectType + ?Sized> ObjectType for &T {}

impl<T: ObjectType + ?Sized> ObjectType for Box<T> {}

impl<T: ObjectType + ?Sized> ObjectType for Arc<T> {}

/// A GraphQL interface.
pub trait InterfaceType: ContainerType {}

/// A GraphQL interface.
pub trait UnionType: ContainerType {}

/// A GraphQL input object.
pub trait InputObjectType: InputType {}

/// A GraphQL oneof input object.
pub trait OneofObjectType: InputObjectType {}

impl<T: OutputType + ?Sized> OutputType for Box<T> {
    const TYPE_REF: registry::TypeRef = T::TYPE_REF;

    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn create_type_info(registry: &mut Registry) -> String {
        T::create_type_info(registry)
    }

    const MAY_BATCH: bool = T::MAY_BATCH;

    fn batches(&self, scope: WriteScope<'_>, field: &Positioned<Field>) -> Option<bool> {
        T::batches(self.as_ref(), scope, field)
    }

    fn resolve_rows<'a>(rows: Rows<'a, Self>) -> BoxColumn<'a> {
        T::resolve_rows(rows.map(|value| value.as_ref()))
    }

    fn write_now(
        &self,
        scope: WriteScope<'_>,
        field: &Positioned<Field>,
        out: &mut JsonWriter,
    ) -> bool {
        T::write_now(self.as_ref(), scope, field, out)
    }

    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn resolve<'a>(
        &'a self,
        ctx: &'a ContextSelectionSet<'a>,
        field: &'a Positioned<Field>,
    ) -> impl Future<Output = ServerResult<Value>> + Send + 'a {
        T::resolve(self.as_ref(), ctx, field)
    }
}

impl<T: InputType> InputType for Box<T> {
    type RawValueType = T::RawValueType;

    const TYPE_REF: registry::TypeRef = T::TYPE_REF;

    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn create_type_info(registry: &mut Registry) -> String {
        T::create_type_info(registry)
    }

    fn parse(value: Option<ConstValue>) -> InputValueResult<Self> {
        T::parse(value)
            .map(Box::new)
            .map_err(InputValueError::propagate)
    }

    fn to_value(&self) -> ConstValue {
        T::to_value(&self)
    }

    fn as_raw_value(&self) -> Option<&Self::RawValueType> {
        self.as_ref().as_raw_value()
    }
}

impl<T: OutputType + ?Sized> OutputType for Arc<T> {
    const TYPE_REF: registry::TypeRef = T::TYPE_REF;

    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn create_type_info(registry: &mut Registry) -> String {
        T::create_type_info(registry)
    }

    const MAY_BATCH: bool = T::MAY_BATCH;

    fn batches(&self, scope: WriteScope<'_>, field: &Positioned<Field>) -> Option<bool> {
        T::batches(self.as_ref(), scope, field)
    }

    fn resolve_rows<'a>(rows: Rows<'a, Self>) -> BoxColumn<'a> {
        T::resolve_rows(rows.shared(|value| value.as_ref()))
    }

    fn write_now(
        &self,
        scope: WriteScope<'_>,
        field: &Positioned<Field>,
        out: &mut JsonWriter,
    ) -> bool {
        T::write_now(&**self, scope, field, out)
    }

    // Returns the inner future rather than wrapping it in another state machine.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    fn resolve<'a>(
        &'a self,
        ctx: &'a ContextSelectionSet<'a>,
        field: &'a Positioned<Field>,
    ) -> impl Future<Output = ServerResult<Value>> + Send + 'a {
        T::resolve(&**self, ctx, field)
    }
}

impl<T: InputType> InputType for Arc<T> {
    type RawValueType = T::RawValueType;

    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn create_type_info(registry: &mut Registry) -> String {
        T::create_type_info(registry)
    }

    fn parse(value: Option<ConstValue>) -> InputValueResult<Self> {
        T::parse(value)
            .map(Arc::new)
            .map_err(InputValueError::propagate)
    }

    fn to_value(&self) -> ConstValue {
        T::to_value(&self)
    }

    fn as_raw_value(&self) -> Option<&Self::RawValueType> {
        self.as_ref().as_raw_value()
    }
}

impl<T: OutputType + ?Sized> OutputType for Weak<T> {
    fn type_name() -> Cow<'static, str> {
        <Option<Arc<T>> as OutputType>::type_name()
    }

    fn create_type_info(registry: &mut Registry) -> String {
        <Option<Arc<T>> as OutputType>::create_type_info(registry)
    }

    async fn resolve(
        &self,
        ctx: &ContextSelectionSet<'_>,
        field: &Positioned<Field>,
    ) -> ServerResult<Value> {
        self.upgrade().resolve(ctx, field).await
    }
}

#[doc(hidden)]
pub trait ComplexObject {
    fn fields(registry: &mut registry::Registry) -> Vec<(String, registry::MetaField)>;

    /// The fields for the `SimpleObject`'s static table: a table of their own
    /// when the derive could build one, otherwise `fields`.
    #[doc(hidden)]
    const FIELD_LIST: registry::FieldList =
        registry::FieldList::Code(<Self as ComplexObject>::fields);

    /// Resolves a field into a boxed future that owns its context, or into one
    /// that gives `None` when there is no such field.
    fn resolve_field_boxed<'a>(&'a self, ctx: Context<'a>) -> BoxFieldResult<'a>;

    /// The fields with a `#[graphql(batch)]` resolver.
    #[doc(hidden)]
    const BATCH_FIELDS: &'static [&'static str] = &[];

    /// See `ContainerType::resolve_batch`.
    #[doc(hidden)]
    fn resolve_batch<'a>(
        _objects: &'a [&'a Self],
        _slot: u16,
        ctx: Context<'a>,
        _paths: &'a [QueryPathNode<'a>],
    ) -> BoxColumn<'a> {
        Box::pin(std::future::ready(Err(ServerError::new(
            "There is no such batch resolver.",
            Some(ctx.item.pos),
        ))))
    }
}
