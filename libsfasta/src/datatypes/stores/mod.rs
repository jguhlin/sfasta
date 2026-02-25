use super::Loc;

pub trait Builder<T>
where
    T: Send + Sync + Sized,
{
    fn add(&mut self, input: T) -> Result<Vec<Loc>, &str>;
    fn finalize(&mut self) -> Result<(), &str>;
}

pub mod bytes_block_store;
pub mod masking;
pub mod string_block_store;

pub use bytes_block_store::*;
pub use masking::*;
pub use string_block_store::*;
