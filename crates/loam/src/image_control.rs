//! Host-owned, generic live-image lifecycle for authorized Soil applications.
//!
//! The image registry and Store are the existing `loamd` ones. This module is
//! only a typed host seam; it does not start a second runtime or infer an
//! authority from a package name.

use anyhow::Result;
use wasmtime::component::{HasSelf, Linker};

use crate::host::WasiHost;

wasmtime::component::bindgen!({
    path: "../../wit/loam-image-control.wit",
    world: "control-host",
});

pub use self::loam::image_control::control::{Attachment, Capability, Error, EvalResult, Image};

pub trait ImageControl: Send + Sync {
    fn create(&self, id: String, spore: String, context: String) -> Result<Image, Error>;
    fn attach(&self, id: String) -> Result<Image, Error>;
    fn attach_handle(&self, id: String) -> Result<Attachment, Error>;
    fn detach(&self, handle: String) -> Result<(), Error>;
    fn status_handle(&self, handle: String) -> Result<Image, Error>;
    fn capabilities_handle(&self, handle: String) -> Result<Vec<Capability>, Error>;
    fn eval_handle(&self, handle: String, source: String) -> Result<String, Error>;
    fn eval_handle_guarded(
        &self,
        handle: String,
        source: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Result<EvalResult, Error>;
    fn load_handle(
        &self,
        handle: String,
        path: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Result<String, Error>;
    fn flush_handle(
        &self,
        handle: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> Result<String, Error>;
    fn cancel_handle(&self, handle: String) -> Result<(), Error>;
    fn status(&self, id: String) -> Result<Image, Error>;
    fn capabilities(&self, id: String) -> Result<Vec<Capability>, Error>;
    fn eval(&self, id: String, source: String) -> Result<String, Error>;
    fn invoke(&self, id: String, function: String, arguments: String) -> Result<String, Error>;
    fn stop(&self, id: String) -> Result<(), Error>;
}

pub fn add_to_linker<T>(linker: &mut Linker<T>) -> Result<()>
where
    T: self::loam::image_control::control::Host + 'static,
{
    self::loam::image_control::control::add_to_linker::<T, HasSelf<T>>(linker, |state| state)?;
    Ok(())
}

impl self::loam::image_control::control::Host for WasiHost {
    fn create(
        &mut self,
        id: String,
        spore: String,
        context: String,
    ) -> std::result::Result<Image, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .create(id, spore, context)
    }

    fn attach(&mut self, id: String) -> std::result::Result<Image, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .attach(id)
    }

    fn attach_handle(&mut self, id: String) -> std::result::Result<Attachment, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .attach_handle(id)
    }

    fn detach(&mut self, handle: String) -> std::result::Result<(), Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .detach(handle)
    }

    fn status_handle(&mut self, handle: String) -> std::result::Result<Image, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .status_handle(handle)
    }

    fn capabilities_handle(
        &mut self,
        handle: String,
    ) -> std::result::Result<Vec<Capability>, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .capabilities_handle(handle)
    }

    fn eval_handle(
        &mut self,
        handle: String,
        source: String,
    ) -> std::result::Result<String, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .eval_handle(handle, source)
    }

    fn eval_handle_guarded(
        &mut self,
        handle: String,
        source: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> std::result::Result<EvalResult, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .eval_handle_guarded(
                handle,
                source,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            )
    }

    fn load_handle(
        &mut self,
        handle: String,
        path: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> std::result::Result<String, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .load_handle(
                handle,
                path,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            )
    }

    fn flush_handle(
        &mut self,
        handle: String,
        expected_generation: u64,
        expected_lease_epoch: u64,
        deadline_ms: u64,
    ) -> std::result::Result<String, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .flush_handle(
                handle,
                expected_generation,
                expected_lease_epoch,
                deadline_ms,
            )
    }

    fn cancel_handle(&mut self, handle: String) -> std::result::Result<(), Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .cancel_handle(handle)
    }

    fn status(&mut self, id: String) -> std::result::Result<Image, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .status(id)
    }

    fn capabilities(&mut self, id: String) -> std::result::Result<Vec<Capability>, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .capabilities(id)
    }

    fn eval(&mut self, id: String, source: String) -> std::result::Result<String, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .eval(id, source)
    }

    fn invoke(
        &mut self,
        id: String,
        function: String,
        arguments: String,
    ) -> std::result::Result<String, Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .invoke(id, function, arguments)
    }

    fn stop(&mut self, id: String) -> std::result::Result<(), Error> {
        self.image_control
            .as_ref()
            .ok_or(Error::Unavailable)?
            .stop(id)
    }
}
