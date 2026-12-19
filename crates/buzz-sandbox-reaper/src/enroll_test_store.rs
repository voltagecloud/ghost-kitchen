use super::{ProfileStore, StoreFailed, Stored};
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Mutex};

/// A profile store keyed by ARN.
#[derive(Default)]
pub(crate) struct MapStore(pub(crate) Mutex<BTreeMap<String, String>>);

impl ProfileStore for MapStore {
    fn get<'a>(
        &'a self,
        arn: &'a str,
        _region: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Stored>, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            Ok(self.0.lock().unwrap().get(arn).map(|text| Stored {
                text: zeroize::Zeroizing::new(text.clone()),
                version_id: "v".into(),
                created: None,
            }))
        })
    }

    fn put<'a>(
        &'a self,
        arn: &'a str,
        _region: &'a str,
        profile: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, StoreFailed>> + Send + 'a>> {
        Box::pin(async move {
            self.0.lock().unwrap().insert(arn.into(), profile.into());
            Ok("v".into())
        })
    }
}
