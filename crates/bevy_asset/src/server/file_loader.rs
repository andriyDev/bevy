use core::any::TypeId;
use std::path::Path;

use alloc::{boxed::Box, string::ToString, sync::Arc, vec, vec::Vec};
use atomicow::CowArc;
use bevy_platform::{
    collections::{hash_map::EntryRef, HashMap, HashSet},
    sync::{PoisonError, RwLock, RwLockReadGuard},
};
use bevy_tasks::{IoTaskPool, Task};

use crate::{
    io::{AssetReaderError, AssetSourceId, AssetSources, Reader},
    meta::{AssetActionMinimal, AssetMetaDyn, AssetMetaMinimal, MetaTransform},
    server::loaders::AssetLoaders,
    AssetIndex, AssetLoadError, AssetMetaCheck, AssetPath, AssetServerMode, DeserializeMetaError,
    ErasedAssetIndex, ErasedAssetLoader, MissingAssetLoaderForTypeNameError,
};

/// Struct managing the loads of each "file" in the complete [`bevy_assets`] virtual file system.
pub(crate) struct FileLoader {
    /// The mapping from the file's (virtual) path to the info about that file.
    file_to_info: HashMap<(AssetSourceId<'static>, CowArc<'static, Path>), FileInfo>,
    /// The mode in which this loader should load assets from sources.
    mode: AssetServerMode,
    /// Options for how meta files are checked when performing loads.
    meta_check: AssetMetaCheck,
    /// The asset sources that will be used to load asset data.
    sources: Arc<AssetSources>,
    /// The loaders that will be used to initiate any loads.
    loaders: Arc<RwLock<AssetLoaders>>,
    /// The stats for this file loader.
    stats: FileLoadStats,
}

/// Info about a single asset in the virtual file system.
#[derive(Default)]
struct FileInfo {
    /// The root assets that have requested this file to be loaded.
    ///
    /// If an asset only has interested root assets and loading resolves a different final asset
    /// type, the load can be aborted early (as opposed to loading the whole file and then dropping
    /// the data later when the types don't match).
    ///
    /// Maps to the ID in [`Self::meta_transforms`].
    interested_root_assets: HashSet<ErasedAssetIndex>,
    /// The sub-assets that have requested this file to be loaded.
    ///
    /// Since a loader can produce any type of subasset, if a single subasset is loaded, we must
    /// load the whole file unconditionally.
    ///
    /// Maps to the ID in [`Self::meta_transforms`].
    interested_sub_assets: HashSet<ErasedAssetIndex>,
    /// The untyped assets that have requested this file to be loaded.
    ///
    /// Untyped assets are "happy" with any asset type, therefore if there are any untyped assets,
    /// the load cannot be aborted (unless they are all dropped).
    ///
    /// Maps to the ID in [`Self::meta_transforms`].
    interested_untyped_assets: HashSet<AssetIndex>,

    /// The meta transforms to attempt to apply, in order.
    meta_transforms: Vec<MetaTransform>,

    /// The current load of this file.
    ///
    /// If [`None`], then the file is not currently being loaded.
    current_load: Option<Task<()>>,
    /// The asset type that the resolved loader would produce the last time this file was loaded.
    ///
    /// During the process of loading, the type of asset that will be loaded is resolved. This
    /// allows any future load requests to immediately resolve; there's no reason to initate a load
    /// at all if the type of asset will be wrong anyway.
    ///
    /// This field is set in the middle of loading the file (as opposed to waiting for the end).
    /// This field is then only set back to [`None`] when hot-reloading assets.
    resolved_root_asset_type: Option<TypeId>,
    /// Files that depend on this file's data.
    // TODO: These keys are kinda big. Should we store `FileInfo` in a SlotMap and store SlotMap
    // keys here instead?
    file_dependents: HashSet<(AssetSourceId<'static>, CowArc<'static, Path>)>,
    /// Files that this file's loader depends on.
    file_dependencies: HashSet<(AssetSourceId<'static>, CowArc<'static, Path>)>,
}

impl FileInfo {
    /// Returns whether any assets are interested in loading this file.
    fn has_interested_assets(&self) -> bool {
        !self.interested_root_assets.is_empty()
            || !self.interested_sub_assets.is_empty()
            || !self.interested_untyped_assets.is_empty()
    }

    /// Returns whether anything is interested in this file (for the purposes of reloading).
    fn has_any_interest(&self) -> bool {
        self.has_interested_assets() || !self.file_dependents.is_empty()
    }
}

/// Defines an asset that is interested in a file load.
#[derive(Copy, Clone, Debug)]
pub(crate) enum InterestedAsset {
    /// The asset is for a typed-asset load.
    Typed(ErasedAssetIndex),
    /// The asset is for an untyped-asset load. This means its type is implicitly
    /// [`LoadedUntypedAsset`].
    Untyped(AssetIndex),
}

impl FileLoader {
    /// Creates a new instance from the loaders that should be used.
    pub(crate) fn new(loaders: Arc<RwLock<AssetLoaders>>) -> Self {
        Self {
            file_to_info: Default::default(),
            stats: Default::default(),
            loaders,
        }
    }

    /// Records that an asset is interested in the given `asset_path` file.
    ///
    /// The given `interested_asset` can only be called at most once.
    ///
    /// If `do_not_load` is true, this interest **should not** start a load of the asset. This is an
    /// escape hatch for situations that want to be triggered by a reload, but should not trigger a
    /// load themselves.
    pub(crate) fn record_asset_interest(
        &mut self,
        asset_path: AssetPath<'static>,
        interested_asset: InterestedAsset,
        meta_transform: Option<MetaTransform>,
        do_not_load: bool,
    ) {
        let (source, path, label) = asset_path.parts();
        let file_info = self.file_to_info.entry((source, path)).or_default();

        match interested_asset {
            InterestedAsset::Untyped(asset_index) => {
                file_info.interested_untyped_assets.insert(asset_index);
            }
            InterestedAsset::Typed(erased_index) => {
                if label.is_some() {
                    file_info.interested_sub_assets.insert(erased_index);
                } else {
                    file_info.interested_root_assets.insert(erased_index);
                }
            }
        }

        if do_not_load {
            return;
        }

        if let Some(meta_transform) = meta_transform {
            // TODO: Maybe we should reload the file here? Since the settings *could* affect whether
            // the file successfully loads.
            file_info.meta_transforms.push(meta_transform);
        }

        if let Some(resolved_root_asset_type) = file_info.resolved_root_asset_type
            && label.is_none()
            && let InterestedAsset::Typed(erased_index) = interested_asset
            && erased_index.type_id != resolved_root_asset_type
        {
            // We're doing a root asset load, but the previously-resolved asset type doesn't match.
            // TODO: Log a warning?
            return;
        }

        if file_info.current_load.is_some() {
            // There's already a load in progress. Don't start one.
            return;
        }

        Self::start_file_load(file_info, self.loaders.clone());
    }

    /// Removes a previously recorded interest in the given `asset_path`.
    ///
    /// The pair of `asset_path` and `interested_asset` must have previously been used to call
    /// [`Self::record_asset_interest`], and must only be called at most once for this pair.
    pub(crate) fn remove_asset_interest(
        &mut self,
        asset_path: AssetPath<'static>,
        interested_asset: InterestedAsset,
    ) {
        let (source, path, label) = asset_path.parts();
        let file_path = (source, path);
        let Some(file_info) = self.file_to_info.get_mut(&file_path) else {
            // Nothing to do. The load never existed.
            return;
        };

        match interested_asset {
            InterestedAsset::Untyped(asset_index) => {
                file_info.interested_untyped_assets.remove(&asset_index);
            }
            InterestedAsset::Typed(erased_index) => {
                if label.is_some() {
                    file_info.interested_sub_assets.remove(&erased_index);
                } else {
                    file_info.interested_root_assets.remove(&erased_index);
                }
            }
        }

        if !file_info.has_interested_assets() {
            // No one cares anymore about the load if one exists. Cancel it.
            file_info.current_load = None;

            if !file_info.has_any_interest() {
                // No one cares about this file anymore. Delete its info.
                self.remove_entry(&file_path);
            }
        }
    }

    /// Removes the entry for `file_path`.
    ///
    /// Panics if `file_path` is not a valid entry.
    fn remove_entry(&mut self, file_path: &(AssetSourceId<'static>, CowArc<'static, Path>)) {
        let info = self.file_to_info.remove(file_path).unwrap();
        debug_assert!(!info.has_any_interest());
        Self::remove_from_dependents(file_path, &info.file_dependencies, self);
    }

    /// Removes `file_path` from all [`FileInfo::file_dependents`] entries for a given file's
    /// dependencies.
    fn remove_from_dependents(
        file_path: &(AssetSourceId<'static>, CowArc<'static, Path>),
        file_dependencies: &HashSet<(AssetSourceId<'static>, CowArc<'static, Path>)>,
        file_loader: &mut FileLoader,
    ) {
        for dependency in file_dependencies {
            let EntryRef::Occupied(mut entry) = file_loader.file_to_info.entry_ref(dependency)
            else {
                // We only ever remove entries if they have no file dependents, which means this
                // dependency must still exist.
                unreachable!()
            };
            entry.get_mut().file_dependents.remove(file_path);
            if !entry.get().has_any_interest() {
                let dependency_info = entry.remove();
                Self::remove_from_dependents(
                    file_path,
                    &dependency_info.file_dependencies,
                    file_loader,
                );
            }
        }
    }

    /// Sets the root asset type determined by loading the asset.
    fn set_resolved_root_type(
        &mut self,
        file_path: &(AssetSourceId<'static>, CowArc<'static, Path>),
        resolved_type: TypeId,
    ) {
        let Some(file_info) = self.file_to_info.get_mut(file_path) else {
            // We only ever call this function after starting a load, so the file path must exist.
            panic!();
        };

        file_info.resolved_root_asset_type = Some(resolved_type);
        let mut cancel_load = file_info.interested_sub_assets.is_empty()
            && file_info.interested_untyped_assets.is_empty();
        for root_index in file_info.interested_root_assets.iter() {
            if root_index.type_id == resolved_type {
                cancel_load = false;
            } else {
                // TODO: Log a warning.
            }
        }

        if cancel_load {
            file_info.current_load = None;
        }
    }

    /// Triggers that a file should be reloaded.
    ///
    /// The file only reloads if something is actually interested in it.
    pub(crate) fn reload_file(
        &mut self,
        file_path: &(AssetSourceId<'static>, CowArc<'static, Path>),
        meta_changed: bool,
    ) {
        let Some(file_info) = self.file_to_info.get_mut(file_path) else {
            // If we try to reload a file but we have no info for that file, then we don't care
            // about reloading the file because no one is interested in the file.
            return;
        };

        // TODO: Should we erase the file dependencies here? The reload will update our file
        // dependencies once it's done.

        if meta_changed {
            // Since the meta file changed (added, deleted, modified), the loader that was selected
            // may have changed, so we can't trust the resolved root asset type anymore. The reload
            // will update it (if we need to issue a reload).
            file_info.resolved_root_asset_type = None;
        }

        // Cancel whatever load we currently have. Its results are likely from reading an old
        // version of the file.
        file_info.current_load = None;

        let trigger_load = 'trigger_load: {
            if !file_info.interested_untyped_assets.is_empty()
                || !file_info.interested_sub_assets.is_empty()
            {
                break 'trigger_load true;
            }

            let Some(resolved_root_asset_type) = file_info.resolved_root_asset_type else {
                // We don't know what the resolved root type is, so any of the interested root
                // assets might be correct.
                break 'trigger_load !file_info.interested_root_assets.is_empty();
            };

            for root_asset in file_info.interested_root_assets.iter() {
                // We only care about a root asset load if it matches the resolved root type.
                // Otherwise, the load will just bail out later anyway.
                if root_asset.type_id == resolved_root_asset_type {
                    break 'trigger_load true;
                }
            }

            // There are no handles interested in this asset, so there's no point in loading.
            false
        };

        if trigger_load {
            FileLoader::start_file_load(file_info, self.loaders.clone());
        }

        // Even if nothing is interested in the regular asset load, a file dependent still might
        // need to reload (or one of its dependents).
        for dependent in file_info.file_dependents.clone() {
            // The meta file of the dependent hasn't changed.
            self.reload_file(&dependent, /*meta_changed=*/ false);
        }
    }

    /// Starts a load of a file.
    fn start_file_load(file_info: &mut FileInfo, loaders: Arc<RwLock<AssetLoaders>>) {
        let task = IoTaskPool::get().spawn(async move {
            let _loaders = loaders;
            // TODO: Actually do the load. Hard because we need to release the file_info on
            // single-threaded.
        });
        file_info.current_load = Some(task);
    }

    /// Update the state after a file successfully completed loading.
    fn complete_file_load(
        &mut self,
        file_path: &(AssetSourceId<'static>, CowArc<'static, Path>),
        file_dependencies: HashSet<(AssetSourceId<'static>, CowArc<'static, Path>)>,
    ) {
        // It's possible that the load was cancelled, but the load still finished. Bail out if
        // that's the case.
        let Some(file_info) = self.file_to_info.get_mut(file_path) else {
            return;
        };

        file_info.current_load = None;

        for dependency in file_dependencies.iter() {
            let dependency_info = match self.file_to_info.entry_ref(dependency) {
                EntryRef::Occupied(entry) => entry.into_mut(),
                EntryRef::Vacant(entry) => entry.insert(FileInfo::default()),
            };
            dependency_info.file_dependents.insert(file_path.clone());
        }

        // Unwrap is safe because we already accessed this element.
        let file_info = self.file_to_info.get_mut(file_path).unwrap();
        file_info.file_dependencies = file_dependencies;

        // TODO: Notify the load state of the success for some loads and the failure of others.
    }

    /// Update the state after a file failed to load its asset.
    fn fail_file_load(
        &mut self,
        file_path: &(AssetSourceId<'static>, CowArc<'static, Path>),
        mut fail_id_fn: impl FnMut(InterestedAsset),
    ) {
        // It's possible that the load was cancelled, but the load still finished. Bail out if
        // that's the case.
        let Some(file_info) = self.file_to_info.get_mut(file_path) else {
            return;
        };
        file_info.current_load = None;
        for &id in file_info
            .interested_root_assets
            .iter()
            .chain(file_info.interested_sub_assets.iter())
        {
            fail_id_fn(InterestedAsset::Typed(id));
        }
        for &id in file_info.interested_untyped_assets.iter() {
            fail_id_fn(InterestedAsset::Untyped(id));
        }
    }

    /// Gets the stats for this loader.
    pub(crate) fn stats(&self) -> &FileLoadStats {
        &self.stats
    }

    pub(crate) async fn get_meta_loader_and_reader<'a>(
        sources: &'a AssetSources,
        mode: AssetServerMode,
        meta_check: &AssetMetaCheck,
        asset_path: &'a AssetPath<'_>,
        loaders: &RwLock<AssetLoaders>,
    ) -> Result<
        (
            Box<dyn AssetMetaDyn>,
            Arc<dyn ErasedAssetLoader>,
            Box<dyn Reader + 'a>,
        ),
        AssetLoadError,
    > {
        let source = sources.get(asset_path.source())?;
        let asset_reader = match mode {
            AssetServerMode::Unprocessed => source.reader(),
            AssetServerMode::Processed => source.processed_reader()?,
        };
        let read_meta = match &meta_check {
            AssetMetaCheck::Always => true,
            AssetMetaCheck::Paths(paths) => paths.contains(asset_path),
            AssetMetaCheck::Never => false,
        };

        fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<T> {
            lock.read().unwrap_or_else(PoisonError::into_inner)
        }

        // Scope the meta reader up here. This allows the reader to be "transactional": for sources
        // that want to lock the asset before reading it (e.g., with a RwLock), this allows the meta
        // reader to take the RwLock, and since it overlaps with the asset reader, the asset reader
        // can "take over" the RwLock before the meta reader gets dropped.
        let mut meta_reader;

        let (meta, loader) = if read_meta {
            match asset_reader.read_meta(asset_path.path_cow()).await {
                Ok(new_meta_reader) => {
                    meta_reader = new_meta_reader;
                    let mut meta_bytes = vec![];
                    meta_reader
                        .read_to_end(&mut meta_bytes)
                        .await
                        .map_err(|err| AssetLoadError::AssetReaderError(err.into()))?;
                    // TODO: this isn't fully minimal yet. we only need the loader
                    let minimal: AssetMetaMinimal =
                        ron::de::from_bytes(&meta_bytes).map_err(|e| {
                            AssetLoadError::DeserializeMeta {
                                path: asset_path.clone_owned(),
                                error: DeserializeMetaError::DeserializeMinimal(e).into(),
                            }
                        })?;
                    let loader_name = match minimal.asset {
                        AssetActionMinimal::Load { loader } => loader,
                        AssetActionMinimal::Process { .. } => {
                            return Err(AssetLoadError::CannotLoadProcessedAsset {
                                path: asset_path.clone_owned(),
                            })
                        }
                        AssetActionMinimal::Ignore => {
                            return Err(AssetLoadError::CannotLoadIgnoredAsset {
                                path: asset_path.clone_owned(),
                            })
                        }
                    };
                    let error = || MissingAssetLoaderForTypeNameError {
                        type_name: loader_name.clone(),
                    };
                    let loader = read_lock(loaders)
                        .get_by_name(&loader_name)
                        .ok_or_else(error)?
                        .get()
                        .await
                        .map_err(|_| error())?;
                    let meta = loader.deserialize_meta(&meta_bytes).map_err(|e| {
                        AssetLoadError::DeserializeMeta {
                            path: asset_path.clone_owned(),
                            error: e.into(),
                        }
                    })?;

                    (meta, loader)
                }
                Err(AssetReaderError::NotFound(_)) => {
                    // TODO: Handle error transformation
                    let loader = { read_lock(loaders).find(asset_path) };

                    let error = || AssetLoadError::MissingAssetLoader(asset_path.to_string());

                    let loader = loader.ok_or_else(error)?.get().await.map_err(|_| error())?;

                    let meta = loader.default_meta();
                    (meta, loader)
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            let loader = { read_lock(loaders).find(asset_path) };

            let error = || AssetLoadError::MissingAssetLoader(asset_path.to_string());

            let loader = loader.ok_or_else(error)?.get().await.map_err(|_| error())?;

            let meta = loader.default_meta();
            (meta, loader)
        };
        let reader = asset_reader.read(asset_path.path_cow()).await?;
        Ok((meta, loader, reader))
    }
}

/// Tracks statistics about loading files by the asset server.
#[derive(Default)]
pub(crate) struct FileLoadStats {
    /// The number of load tasks that have been started.
    pub(crate) started_load_tasks: usize,
}
