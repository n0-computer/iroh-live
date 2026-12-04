//! Video from moq broadcasts on Bevy textures.
//!
//! [`VideoTexture`] is a component that holds a [`VideoFrames`] stream, from
//! a player or from a local source. [`VideoTexturePlugin`] draws the newest
//! frame of every such stream into an [`Image`]. When the entity has a
//! [`StandardMaterial`], the plugin sets the image as its base color texture,
//! so any mesh shows the video. Other users of the image, such as a UI node,
//! take it from [`VideoTexture::image`].
//!
//! Frames are drawn on the GPU, on Bevy's own device, by moq-video's
//! [`Renderer`]: a hardware-decoded DMA-BUF is imported without a copy, a CPU
//! frame is uploaded as its YUV planes, and a shader converts either to RGB.
//! A frame the renderer refuses, such as a GPU surface with no importer on this
//! platform, is converted to RGBA on the CPU and uploaded instead.
//!
//! [`Renderer`]: https://docs.rs/moq-video/latest/moq_video/render/struct.Renderer.html
//!
//! With the `player` feature, on by default, [`VideoTexture::from_player`]
//! keeps the player that feeds it playing, sound included, and [`Volume`]
//! sets that player's volume.
//!
//! Players and network tasks spawn onto a Tokio runtime. [`TokioPlugin`]
//! enters one on the threads Bevy runs systems on, so a system can start
//! them as it is. A system that needs a task's result, such as a connect or a
//! file dialog, keeps a [`Pending`] and polls it on each frame.
//!
//! ```no_run
//! use bevy::prelude::*;
//! use moq_ext_bevy::{VideoTexture, VideoTexturePlugin};
//! # fn frames() -> moq_ext_sources::VideoFrames { unimplemented!() }
//!
//! fn setup(
//!     mut commands: Commands,
//!     mut meshes: ResMut<Assets<Mesh>>,
//!     mut materials: ResMut<Assets<StandardMaterial>>,
//! ) {
//!     commands.spawn((
//!         Mesh3d(meshes.add(Cuboid::default())),
//!         MeshMaterial3d(materials.add(StandardMaterial::default())),
//!         VideoTexture::new(frames()),
//!     ));
//! }
//!
//! App::new()
//!     .add_plugins((DefaultPlugins, VideoTexturePlugin::default()))
//!     .add_systems(Startup, setup)
//!     .run();
//! ```

use std::{collections::HashMap, sync::Arc};

use bevy::{
    asset::RenderAssetUsages,
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        render_asset::RenderAssets,
        render_resource::{Extent3d, TextureDimension, TextureFormat},
        renderer::{RenderDevice, RenderQueue},
        texture::GpuImage,
    },
};
#[cfg(feature = "player")]
use moq_ext_player::Player;
pub use moq_ext_sources::{VideoFrames, pending::Pending};
use moq_video::{
    Frame, Surface,
    render::{Config, Renderer},
};
use tracing::{debug, info, warn};

pub use self::runtime::TokioPlugin;

mod runtime;

/// Adds the systems that draw each [`VideoTexture`] into its material.
#[derive(Debug, Default, Clone, Copy)]
pub struct VideoTexturePlugin {
    /// Whether to convert every frame to RGBA on the CPU instead of on the GPU.
    ///
    /// This downloads hardware-decoded frames. It is meant for comparing the
    /// two paths and for working around a driver whose import misbehaves.
    pub cpu_only: bool,
}

impl Plugin for VideoTexturePlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(PostUpdate, take_video_frames);
        #[cfg(feature = "player")]
        app.add_systems(PostUpdate, apply_volumes);
        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            warn!("no render app, so video textures stay empty");
            return;
        };
        render_app
            .init_resource::<ExtractedVideos>()
            .insert_resource(VideoRenderers {
                cpu_only: self.cpu_only,
                videos: HashMap::new(),
            })
            .add_systems(ExtractSchedule, extract_videos)
            .add_systems(Render, draw_videos.in_set(RenderSystems::PrepareResources));
    }
}

/// Draws a video stream into an image, and shows it on the entity's material.
///
/// Each frame, [`VideoTexturePlugin`] takes the newest picture, if a new one
/// arrived, and draws it into [`image`](Self::image). With a
/// [`MeshMaterial3d<StandardMaterial>`] on the entity, the image becomes the
/// material's base color texture. The material should not be shared with
/// other entities, since they would show the same video.
#[derive(Component)]
pub struct VideoTexture {
    frames: VideoFrames,
    /// The frame taken this update, for the render world to draw.
    frame: Option<Arc<Frame>>,
    /// The image the frames are drawn into, once the first one arrived.
    image: Option<Handle<Image>>,
    /// The picture size the image was created at.
    size: UVec2,
    /// The player the frames come from, kept playing while this lives.
    #[cfg(feature = "player")]
    player: Option<Player>,
}

impl std::fmt::Debug for VideoTexture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoTexture")
            .field("image", &self.image)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl VideoTexture {
    /// Creates a component that shows `frames`.
    pub fn new(frames: VideoFrames) -> Self {
        Self {
            frames,
            frame: None,
            image: None,
            size: UVec2::ZERO,
            #[cfg(feature = "player")]
            player: None,
        }
    }

    /// Creates a component that shows `player`'s video and keeps the player, with its audio, playing.
    ///
    /// Dropping the component stops the player. A [`Volume`] on the entity
    /// sets the player's volume.
    #[cfg(feature = "player")]
    pub fn from_player(player: Player) -> Self {
        let frames = player.video_frames();
        Self {
            player: Some(player),
            ..Self::new(frames)
        }
    }

    /// Returns the player the video comes from, if the component was made [`from_player`](Self::from_player).
    #[cfg(feature = "player")]
    pub fn player(&self) -> Option<&Player> {
        self.player.as_ref()
    }

    /// Returns the image the video is drawn into, once the first frame arrived.
    ///
    /// A picture of a new size gets a new image, since a texture cannot change
    /// size. Code that shows the image somewhere other than the material reads
    /// the handle again on each frame.
    pub fn image(&self) -> Option<&Handle<Image>> {
        self.image.as_ref()
    }

    /// Returns the size of the newest picture, or zero before the first.
    pub fn size(&self) -> UVec2 {
        self.size
    }
}

/// The volume of the entity's [`VideoTexture`] player, 1.0 at full and 0.0 muted.
///
/// Applies to a component made with [`VideoTexture::from_player`], when the
/// volume changes or such a component is added. Set it with `set_if_neq` from a system
/// that runs every frame, so an unchanged volume is not sent again.
#[cfg(feature = "player")]
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct Volume(pub f32);

/// Matches an entity whose [`Volume`] changed or whose [`VideoTexture`] is new.
#[cfg(feature = "player")]
type VolumeOrPlayerNew = Or<(Changed<Volume>, Added<VideoTexture>)>;

/// Sets each player's volume from its entity's [`Volume`] when that changes or the player is new.
#[cfg(feature = "player")]
fn apply_volumes(videos: Query<(&VideoTexture, &Volume), VolumeOrPlayerNew>) {
    for (video, volume) in &videos {
        if let Some(player) = &video.player {
            player.set_volume(volume.0);
        }
    }
}

/// Takes the newest frame of every [`VideoTexture`] for the render world.
///
/// A frame of a new size gets a new, uninitialised image, set on the
/// material if there is one, since a texture cannot change size. The render
/// world fills it.
fn take_video_frames(
    mut videos: Query<(&mut VideoTexture, Option<&MeshMaterial3d<StandardMaterial>>)>,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    for (mut video, material) in &mut videos {
        video.frame = video.frames.try_next();
        let Some(frame) = &video.frame else {
            continue;
        };
        let size = UVec2::new(frame.surface.width(), frame.surface.height());
        if size == video.size && video.image.is_some() {
            continue;
        }
        debug!(width = size.x, height = size.y, "new video texture");
        let extent = Extent3d {
            width: size.x,
            height: size.y,
            depth_or_array_layers: 1,
        };
        let image = Image::new_uninit(
            extent,
            TextureDimension::D2,
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::default(),
        );
        let handle = images.add(image);
        if let Some(material) = material
            && let Some(mut material) = materials.get_mut(&material.0)
        {
            material.base_color_texture = Some(handle.clone());
        }
        video.image = Some(handle);
        video.size = size;
    }
}

/// One video as the render world sees it this frame.
struct ExtractedVideo {
    entity: Entity,
    image: AssetId<Image>,
    frame: Option<Arc<Frame>>,
}

/// The videos extracted this frame.
#[derive(Resource, Default)]
struct ExtractedVideos(Vec<ExtractedVideo>);

fn extract_videos(
    mut extracted: ResMut<ExtractedVideos>,
    videos: Extract<Query<(Entity, &VideoTexture)>>,
) {
    extracted.0.clear();
    for (entity, video) in &videos {
        if let Some(image) = &video.image {
            extracted.0.push(ExtractedVideo {
                entity,
                image: image.id(),
                frame: video.frame.clone(),
            });
        }
    }
}

/// How a frame reached its texture, logged when it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path {
    /// A GPU surface imported without a copy, converted by a shader.
    GpuImport,
    /// CPU YUV planes uploaded, converted by a shader.
    GpuUpload,
    /// Converted to RGBA on the CPU and uploaded.
    Cpu,
}

/// The render-world state of one video.
struct VideoRenderer {
    /// `None` when the renderer could not be built on this device.
    renderer: Option<Renderer>,
    /// The newest frame not yet drawn, kept until its image is ready.
    pending: Option<Arc<Frame>>,
    path: Option<Path>,
}

/// One [`VideoRenderer`] per main-world video entity.
#[derive(Resource)]
struct VideoRenderers {
    cpu_only: bool,
    videos: HashMap<Entity, VideoRenderer>,
}

/// Draws each video's pending frame into its image's GPU texture.
fn draw_videos(
    extracted: Res<ExtractedVideos>,
    mut renderers: ResMut<VideoRenderers>,
    images: Res<RenderAssets<GpuImage>>,
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
) {
    let device = device.wgpu_device();
    let queue: &wgpu::Queue = &queue;
    let VideoRenderers { cpu_only, videos } = &mut *renderers;
    videos.retain(|entity, _| extracted.0.iter().any(|video| video.entity == *entity));
    for video in &extracted.0 {
        let state = videos.entry(video.entity).or_insert_with(|| {
            // Output is copied into the image, and `Rgba8Unorm` copies into
            // the image's sRGB format as is: the samples are gamma-encoded.
            let mut config = Config::new();
            config.usage = wgpu::TextureUsages::COPY_SRC;
            let renderer = (!*cpu_only)
                .then(|| Renderer::new(device, queue, config))
                .transpose()
                .inspect_err(
                    |err| warn!(error = %err, "no GPU video renderer, converting on the CPU"),
                )
                .ok()
                .flatten();
            VideoRenderer {
                renderer,
                pending: None,
                path: None,
            }
        });
        if let Some(frame) = &video.frame {
            state.pending = Some(frame.clone());
        }
        let Some(frame) = state.pending.clone() else {
            continue;
        };
        let Some(image) = images.get(video.image) else {
            continue;
        };
        if image.texture.width() != frame.surface.width()
            || image.texture.height() != frame.surface.height()
        {
            continue;
        }
        let path = draw(
            state.renderer.as_mut(),
            device,
            queue,
            &frame,
            &image.texture,
        );
        state.pending = None;
        if let Some(path) = path
            && state.path != Some(path)
        {
            info!(entity = %video.entity, ?path, "video texture path");
            state.path = Some(path);
        }
    }
}

/// Draws `frame` into `target` and returns the path it took.
///
/// Returns `None` when even the CPU conversion failed.
fn draw(
    renderer: Option<&mut Renderer>,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    frame: &Frame,
    target: &wgpu::Texture,
) -> Option<Path> {
    let rendered = renderer.map(|renderer| renderer.render(frame));
    match rendered {
        // The output follows the frame's size, which the caller matched with
        // the target's; a copy out of bounds would be a device error.
        Some(Ok(texture)) if texture.size() == target.size() => {
            let mut encoder = device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_texture(
                texture.as_image_copy(),
                target.as_image_copy(),
                texture.size(),
            );
            queue.submit([encoder.finish()]);
            return Some(match frame.surface {
                Surface::I420(_) => Path::GpuUpload,
                _ => Path::GpuImport,
            });
        }
        Some(Err(err)) => debug!(error = %err, "GPU video render failed, converting on the CPU"),
        _ => {}
    }
    let rgba = frame
        .surface
        .to_rgba(&Default::default())
        .inspect_err(|err| warn!(error = %err, "could not convert a video frame to RGBA"))
        .ok()?;
    queue.write_texture(
        target.as_image_copy(),
        rgba.data(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(rgba.width() * 4),
            rows_per_image: None,
        },
        target.size(),
    );
    Some(Path::Cpu)
}

#[cfg(test)]
mod tests {
    use bevy::asset::AssetPlugin;
    use iroh_live::moq_net::Timestamp;
    use moq_ext_sources::frames::FrameSlot;
    use moq_video::Size;

    use super::*;

    fn frame(width: u32, height: u32) -> Arc<Frame> {
        let rgba = vec![0; width as usize * height as usize * 4];
        let surface = Surface::rgba(&rgba, Size::new(width, height)).expect("an RGBA picture");
        let timestamp = Timestamp::from_micros(0).expect("in range");
        Arc::new(Frame::new(timestamp, surface))
    }

    /// Returns an app that runs the main-world system alone, with no render world.
    fn app() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Image>()
            .init_asset::<StandardMaterial>()
            .add_systems(Update, take_video_frames);
        app
    }

    fn spawn_with_material(app: &mut App, slot: &FrameSlot) -> (Entity, Handle<StandardMaterial>) {
        let material = app
            .world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial::default());
        let entity = app
            .world_mut()
            .spawn((
                VideoTexture::new(slot.frames()),
                MeshMaterial3d(material.clone()),
            ))
            .id();
        (entity, material)
    }

    fn base_color_texture(app: &App, material: &Handle<StandardMaterial>) -> Option<Handle<Image>> {
        let materials = app.world().resource::<Assets<StandardMaterial>>();
        materials.get(material)?.base_color_texture.clone()
    }

    #[test]
    fn first_frame_sets_the_material_texture() {
        let mut app = app();
        let slot = FrameSlot::new();
        let (entity, material) = spawn_with_material(&mut app, &slot);
        app.update();
        let video = app.world().get::<VideoTexture>(entity).expect("a video");
        assert!(video.image().is_none());
        assert!(base_color_texture(&app, &material).is_none());

        slot.send(frame(4, 2));
        app.update();
        let video = app.world().get::<VideoTexture>(entity).expect("a video");
        assert_eq!(video.size(), UVec2::new(4, 2));
        let image = video.image().cloned().expect("an image");
        assert_eq!(base_color_texture(&app, &material), Some(image));
    }

    #[test]
    fn new_size_gets_a_new_image() {
        let mut app = app();
        let slot = FrameSlot::new();
        let (entity, material) = spawn_with_material(&mut app, &slot);
        slot.send(frame(4, 2));
        app.update();
        let first = app
            .world()
            .get::<VideoTexture>(entity)
            .and_then(|v| v.image().cloned());

        slot.send(frame(4, 2));
        app.update();
        let same = app
            .world()
            .get::<VideoTexture>(entity)
            .and_then(|v| v.image().cloned());
        assert_eq!(same, first);

        slot.send(frame(8, 4));
        app.update();
        let video = app.world().get::<VideoTexture>(entity).expect("a video");
        assert_eq!(video.size(), UVec2::new(8, 4));
        let resized = video.image().cloned();
        assert_ne!(resized, first);
        assert_eq!(base_color_texture(&app, &material), resized);
    }

    #[test]
    fn video_without_material_gets_an_image() {
        let mut app = app();
        let slot = FrameSlot::new();
        let entity = app.world_mut().spawn(VideoTexture::new(slot.frames())).id();
        slot.send(frame(4, 2));
        app.update();
        let video = app.world().get::<VideoTexture>(entity).expect("a video");
        let image = video.image().expect("an image");
        let images = app.world().resource::<Assets<Image>>();
        assert_eq!(images.get(image).map(Image::size), Some(UVec2::new(4, 2)));
    }
}
