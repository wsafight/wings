use crate::{ResourceAccount, ScalarModule, ScalarProcess, StackPool, aot_heap::AotHeap};

pub struct DetachedProcess {
    image: Option<ProcessImage>,
}

struct ProcessImage {
    module: ScalarModule,
    account: Option<ResourceAccount>,
    state: i64,
    failed: bool,
    heap: Option<Box<AotHeap>>,
}

impl ScalarProcess {
    pub fn detach(self) -> DetachedProcess {
        let Self {
            module,
            account,
            state,
            failed,
            heap,
            pool,
        } = self;
        drop(pool);
        DetachedProcess {
            image: Some(ProcessImage {
                module,
                account,
                state,
                failed,
                heap,
            }),
        }
    }
}

impl DetachedProcess {
    pub(crate) fn from_initialized(
        module: ScalarModule,
        account: Option<ResourceAccount>,
        state: i64,
        heap: Option<Box<AotHeap>>,
    ) -> Self {
        Self {
            image: Some(ProcessImage {
                module,
                account,
                state,
                failed: false,
                heap,
            }),
        }
    }

    pub(crate) fn state(&self) -> i64 {
        self.image.as_ref().map_or(0, |image| image.state)
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.image.as_ref().is_none_or(|image| image.failed)
    }

    pub(crate) fn heap_ref(&self) -> Option<&AotHeap> {
        self.image.as_ref()?.heap.as_deref()
    }

    pub(crate) fn hibernate(&mut self) -> Result<bool, String> {
        let Some(heap) = self
            .image
            .as_mut()
            .and_then(|image| image.heap.as_deref_mut())
        else {
            return Ok(false);
        };
        heap.hibernate()
    }

    #[inline]
    pub(crate) fn hibernate_if_expanded(&mut self) {
        if let Some(heap) = self
            .image
            .as_mut()
            .and_then(|image| image.heap.as_deref_mut())
        {
            heap.hibernate_if_expanded();
        }
    }

    pub(crate) fn byte_state_snapshot(&self) -> Option<crate::ByteStateSnapshot> {
        let image = self.image.as_ref()?;
        if image.module.manifest().state != wings_abi::ValueType::BytesRef {
            return None;
        }
        image.heap.as_deref()?.byte_state_snapshot()
    }

    pub fn attach(&mut self, pool: &StackPool) -> Result<ScalarProcess, String> {
        let image = self
            .image
            .as_ref()
            .ok_or("process image has already been attached")?;
        image.module.validate_pool(pool)?;
        if image
            .account
            .as_ref()
            .is_some_and(|account| !pool.is_for_process(account))
        {
            return Err(
                "process image requires its original process-accounted stack pool binding".into(),
            );
        }
        if image
            .heap
            .as_ref()
            .is_some_and(|heap| !pool.is_for_process(&heap.account))
        {
            return Err(
                "process image requires its original process-accounted stack pool binding".into(),
            );
        }
        let image = self
            .image
            .take()
            .ok_or_else(|| "detached process image already consumed".to_string())?;
        Ok(ScalarProcess {
            module: image.module,
            account: image.account,
            state: image.state,
            failed: image.failed,
            heap: image.heap,
            pool: Some(pool.clone()),
        })
    }

    #[inline]
    pub(crate) fn attach_trusted_scheduled(&mut self) -> Result<ScalarProcess, String> {
        let image = self
            .image
            .take()
            .ok_or("process image has already been attached")?;
        Ok(ScalarProcess {
            module: image.module,
            account: image.account,
            state: image.state,
            failed: image.failed,
            heap: image.heap,
            pool: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_images_and_managed_heap_storage_are_send_without_unsafe_impls() {
        fn assert_send<Value: Send>() {}
        assert_send::<DetachedProcess>();
        assert_send::<AotHeap>();
    }
}
