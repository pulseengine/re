//! The eval of worker diagnoses: the checks of an answer ([`gate`]), telling a repeated
//! failure from a new one ([`signature`]), the cold judge ([`judge`]) and the run over the
//! corpus ([`run`]), whose cases can be fetched ahead of it ([`saved`]). The cost cap lives with the worker (`crate::worker::meter`), because the
//! parent enforces it.

pub mod gate;
pub mod judge;
pub mod run;
pub mod saved;
pub mod signature;
