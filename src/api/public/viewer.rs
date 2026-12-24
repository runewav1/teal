//! Window-local image viewer. Discovery also works while detached.
use super::{
    Queued, Resources,
    methods::{Empty, context_id},
};
use crate::api::private::{ImageSource, Mutation, Owner, ViewerChange};
use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Open {
    /// Local image file or file:// URI. Relative paths require a known local
    /// terminal cwd. Historical rows do not carry their own working directory.
    path: Option<String>,
    /// Small encoded image, standard base64. The entire request must fit in 4096 bytes.
    base64: Option<String>,
    /// Read a raster image from the owner's clipboard.
    #[serde(default)]
    clipboard: bool,
    /// Terminal for resolving relative paths only.
    #[serde(default = "context_id")]
    id: String,
}

impl Open {
    fn source(self, owner: &Owner<'_>, token: Option<u64>) -> Result<ImageSource> {
        match (self.path, self.base64, self.clipboard) {
            (Some(path), None, false) => owner.image_path(token, &self.id, &path),
            (None, Some(data), false) if !data.is_empty() => Ok(ImageSource::Bytes(
                data_encoding::BASE64
                    .decode(data.as_bytes())
                    .context("bad_request: invalid base64")?,
            )),
            (None, None, true) => Ok(ImageSource::Clipboard),
            _ => anyhow::bail!("bad_request: supply exactly one of path, base64 or clipboard:true"),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Transform {
    /// Absolute scale, 1 for actual size. Omit or pass null to fit.
    #[schemars(range(min = 0.000001, max = 65536))]
    zoom: Option<f32>,
    /// Offset from center in physical pixels, right and down, clamped to the image.
    #[serde(default)]
    pan: [f32; 2],
}

#[derive(Serialize, JsonSchema)]
struct Status<'a> {
    attached: bool,
    loading: bool,
    /// Failure of the most recent open. A failed replacement preserves the previous image.
    error: Option<&'a str>,
    image: Option<Image>,
}

#[derive(Serialize, JsonSchema)]
struct Image {
    width: u32,
    height: u32,
    zoom: f32,
    pan: [f32; 2],
}

impl Resources<'_> {
    pub(super) fn viewer_methods(
        &mut self,
        owner: &Owner<'_>,
        pending: &mut Option<Mutation>,
    ) -> Result<()> {
        let token = self.query.token;
        let mut submit = |change| {
            ensure!(owner.renderer(), "viewer requires an attached renderer");
            *pending = Some(Mutation::Viewer(change));
            Ok(Queued { queued: true })
        };
        self.method(
            "viewer.inspect",
            "Inspect the window image viewer and pending decode",
            |_: Empty| {
                let state = &owner.viewer;
                Ok(Status {
                    attached: owner.renderer(),
                    loading: state.loading,
                    error: state.error.as_deref(),
                    image: state.image.map(|(width, height, zoom, pan)| Image {
                        width,
                        height,
                        zoom,
                        pan,
                    }),
                })
            },
        )?;
        self.method(
            "viewer.open",
            "Queue one path, base64 image or clipboard:true. PNG, JPEG, BMP, GIF, WebP or TIFF; first frame, up to 1 GiB decoded. Check viewer.inspect for completion.",
            |request: Open| submit(ViewerChange::Open(request.source(owner, token)?)),
        )?;
        self.method(
            "viewer.set",
            "Set absolute zoom and pan, or reset to fit with {}",
            |request: Transform| {
                ensure!(
                    request
                        .zoom
                        .is_none_or(|z| (0.000001..=65536.).contains(&z))
                        && request.pan.iter().all(|n| n.is_finite()),
                    "bad_request: invalid zoom or pan"
                );
                submit(ViewerChange::Transform {
                    zoom: request.zoom,
                    pan: request.pan,
                })
            },
        )?;
        self.method(
            "viewer.close",
            "Dismiss the viewer and cancel any pending open",
            |_: Empty| submit(ViewerChange::Close),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Operation, Query};
    use serde_json::json;

    #[test]
    fn viewer_validates_sources_transforms_and_attachment() {
        let call = |attached, method: &str, args| {
            let owner = Owner::new(None, attached, Vec::new, Vec::new);
            let query = Query {
                operation: Operation::Call {
                    method: method.into(),
                    args,
                },
                ..Default::default()
            };
            let mut pending = None;
            Resources::new(&query).viewer_methods(&owner, &mut pending)?;
            Ok::<_, anyhow::Error>(pending)
        };
        for args in [
            json!({}),
            json!({"path":""}),
            json!({"path":"x","clipboard":true}),
            json!({"base64":"!"}),
        ] {
            assert!(call(true, "viewer.open", args).is_err());
        }
        assert!(call(false, "viewer.open", json!({"clipboard":true})).is_err());
        assert!(call(true, "viewer.set", json!({"zoom":0})).is_err());
        assert!(
            matches!(call(true,"viewer.open",json!({"base64":"YWJj"})).unwrap(),
            Some(Mutation::Viewer(ViewerChange::Open(ImageSource::Bytes(data)))) if data==b"abc")
        );
        assert!(matches!(
            call(true, "viewer.close", json!({})).unwrap(),
            Some(Mutation::Viewer(ViewerChange::Close))
        ));
    }
}
