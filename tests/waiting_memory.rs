//! What a list takes while its objects wait for a field. On its own, since it
//! counts every allocation of the process.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering},
};

use async_graphql::{
    ComplexObject, EmptyMutation, EmptySubscription, Object, Schema, SimpleObject,
};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(memory, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const KB: usize = 1024;
const OBJECTS: usize = 1000;

/// Holds 16 KB while it waits.
async fn large() -> usize {
    let buffer = [1u8; 16 * KB];
    tokio::task::yield_now().await;
    buffer.iter().map(|byte| *byte as usize).sum()
}

/// Holds next to nothing while it waits.
async fn small() -> usize {
    tokio::task::yield_now().await;
    1
}

#[derive(SimpleObject)]
#[graphql(complex)]
struct Complex {
    id: usize,
}

#[ComplexObject]
impl Complex {
    async fn large(&self) -> usize {
        large().await
    }

    async fn small(&self) -> usize {
        small().await
    }
}

struct Plain;

#[Object]
impl Plain {
    async fn large(&self) -> usize {
        large().await
    }

    async fn small(&self) -> usize {
        small().await
    }
}

struct Query;

#[Object]
impl Query {
    async fn complex(&self) -> Vec<Complex> {
        (0..OBJECTS).map(|id| Complex { id }).collect()
    }

    async fn plain(&self) -> Vec<Plain> {
        (0..OBJECTS).map(|_| Plain).collect()
    }
}

/// The most memory the query takes at once, for each object of its list.
async fn peak_per_object(query: &str) -> usize {
    let schema = Schema::new(Query, EmptyMutation, EmptySubscription);
    // What the first request sets up is not about the query.
    schema.execute("{ __typename }").await;
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let response = schema.execute(query).await;
    assert_eq!(response.errors, []);
    (PEAK.load(Ordering::Relaxed) - before) / OBJECTS
}

/// An object that waits for a small field does not pay for the largest one of
/// its type.
#[tokio::test]
async fn an_object_waits_with_the_state_of_the_asked_field_only() {
    for list in ["complex", "plain"] {
        let small = peak_per_object(&format!("{{ {list} {{ small }} }}")).await;
        assert!(small < 4 * KB, "{list}: {small} bytes per object");
        let large = peak_per_object(&format!("{{ {list} {{ large }} }}")).await;
        assert!(large > 16 * KB, "{list}: {large} bytes per object");
    }
}
