/// The program's argument count, from a crate of its own: an instrumented
/// build of `hello` then also loads a dependency that needs `profiler_builtins`.
pub fn count() -> usize {
    std::env::args().count()
}
