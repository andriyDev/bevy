use core::{
    any::TypeId,
    task::{Poll, Waker},
};
use std::path::Path;

use alloc::sync::{Arc, Weak};
use atomicow::CowArc;
use bevy_platform::{
    collections::{
        hash_map::{Entry, EntryRef},
        HashMap,
    },
    sync::RwLock,
};
use bevy_tasks::{IoTaskPool, Task};
use bevy_utils::TypeIdHashMap;
use slotmap::{new_key_type, SlotMap};
use thiserror::Error;

use crate::{
    io::AssetSourceId,
    meta::MetaTransform,
    server::{
        file_loader::{FileLoadStats, FileLoader, InterestedAsset},
        load_state_info::{LoadStateInfos, LoadStateKey, PartialPoll},
        loaders::AssetLoaders,
    },
    Asset, AssetHandleProvider, AssetPath, DependencyLoadState, ErasedAssetIndex, Handle,
    LoadState, LoadedFolder, LoadedUntypedAsset, RecursiveDependencyLoadState, StrongHandle,
    UntypedHandle, WaitForAssetError,
};

pub(crate) struct AssetInfos {
    /// Maps the path and type of a typed asset load to the key of that load in
    /// [`Self::typed_load_info`].
    // We store this as a map from path -> type -> key to enable APIs like entry_ref to work (to
    // avoid some path clones).
    // PERF: Should we maybe store a SmallVec or something for the type -> index map?
    path_to_type_to_typed_load: HashMap<AssetPath<'static>, TypeIdHashMap<TypedLoadKey>>,
    /// Maps the path of an untyped asset load to the key of that load in
    /// [`Self::untyped_load_info`].
    path_to_untyped_load: HashMap<AssetPath<'static>, UntypedLoadKey>,
    /// Masp the path of a folder being loaded, to the key of that load in
    /// [`Self::load_folder_info`].
    path_to_load_folder: HashMap<AssetPath<'static>, LoadFolderKey>,

    /// Maps the asset index of an asset to the key of the load it is performing.
    asset_index_to_info_key: HashMap<ErasedAssetIndex, InfoKey>,

    /// Table of info about typed loads of an asset.
    typed_load_info: SlotMap<TypedLoadKey, TypedLoadInfo>,
    /// Table of info about untyped loads of an asset.
    untyped_load_info: SlotMap<UntypedLoadKey, UntypedLoadInfo>,
    /// Table of info about loads of folders.
    load_folder_info: SlotMap<LoadFolderKey, LoadFolderInfo>,
    /// Table of info about adding assets directly (not through a load).
    add_asset_info: SlotMap<AddAssetKey, AddAssetInfo>,

    /// Table of info about the load states of all assets managed by this struct.
    ///
    /// This does not include the load states of assets that were added directly through [`Assets`].
    ///
    /// [`Assets`]: crate::Assets
    load_state_infos: LoadStateInfos,

    /// The handle providers for all the supported asset types.
    handle_providers: TypeIdHashMap<AssetHandleProvider>,
    /// The manager for file loading of assets.
    loader: FileLoader,
}

new_key_type! {
    /// Key for [`TypedLoadInfo`].
    struct TypedLoadKey;
}
new_key_type! {
    /// Key for [`UntypedLoadInfo`].
    struct UntypedLoadKey;
}
new_key_type! {
    /// Key for [`LoadFolderInfo`].
    struct LoadFolderKey;
}
new_key_type! {
    /// Key for [`AddAssetInfo`].
    struct AddAssetKey;
}

/// A key for any kind of info that the [`AssetInfos`] stores.
#[derive(Clone, Copy, Debug)]
enum InfoKey {
    TypedLoad(TypedLoadKey),
    UntypedLoad(UntypedLoadKey),
    LoadFolder(LoadFolderKey),
    AddAsset(AddAssetKey),
}

/// Info about an arbitrary handle.
///
/// This shares the logic for managing the "liveness" of an asset handle.
struct HandleInfo {
    /// The currently live handle to this asset.
    ///
    /// When this handle is dropped, it sends a message to remove the record. If however, another
    /// load arrives for this asset, we increment [`Self::handle_drops_to_skip`], which prevents
    /// the record from being removed.
    handle: Weak<StrongHandle>,
    /// The number of handle drop events that should be skipped before dropping the record.
    ///
    /// This field is incremented whenever we detect the handle was dropped and need to create a new
    /// one for the same asset. This field is decremented when it is positive and a handle drop
    /// message is received (which prevents the record from being removed).
    handle_drops_to_skip: usize,
    /// The asset index of this handle.
    ///
    /// [`Self::handle`] may have been dropped, so we store this redundantly so we still know the
    /// info about the asset.
    asset_index: ErasedAssetIndex,
}

impl HandleInfo {
    /// Creates a new [`HandleInfo`] by reserving a handle of type `type_id`.
    fn new(
        handle_providers: &TypeIdHashMap<AssetHandleProvider>,
        type_id: TypeId,
        path: AssetPath<'static>,
    ) -> Result<(Arc<StrongHandle>, HandleInfo), GetOrCreateHandleError> {
        let Some(handle_provider) = handle_providers.get(&type_id) else {
            return Err(GetOrCreateHandleError::MissingHandleProvider(type_id));
        };
        let handle =
            handle_provider.reserve_handle_with_path(/*asset_server_managed=*/ true, path);
        let handle_info = HandleInfo {
            handle: Arc::downgrade(&handle),
            asset_index: handle.get_erased_index(),
            handle_drops_to_skip: 0,
        };
        Ok((handle, handle_info))
    }

    /// Gets the handle for this info.
    ///
    /// If this function is called, we assume that the asset is still "live", so the handle gets
    /// recreated if it has been dropped.
    fn upgrade(
        &mut self,
        handle_providers: &TypeIdHashMap<AssetHandleProvider>,
        path: &AssetPath<'static>,
    ) -> Arc<StrongHandle> {
        if let Some(handle) = self.handle.upgrade() {
            return handle;
        }
        // Unwrap is safe because we created this `HandleInfo` with this type ID, so it must be
        // registered.
        let handle_provider = handle_providers.get(&self.asset_index.type_id).unwrap();

        // The handle to the asset has been dropped, but we haven't removed the record for it yet
        // (meaning we haven't dropped the asset yet). So allocate a new handle for the existing
        // asset and skip the drop message that we haven't received yet.
        let strong = handle_provider.get_handle(
            self.asset_index.index,
            /*asset_server_managed=*/ true,
            Some(path.clone()),
        );
        self.handle = Arc::downgrade(&strong);
        self.handle_drops_to_skip += 1;
        strong
    }

    /// Handles the drop of this handle.
    ///
    /// Returns whether the record holding this [`HandleInfo`] should be removed.
    fn handle_drop(&mut self) -> bool {
        if self.handle_drops_to_skip > 0 {
            self.handle_drops_to_skip -= 1;
            return false;
        }
        true
    }

    /// Reserves a handle of type `type_id`.
    ///
    /// Do not use this outside [`HandleInfo`].
    fn reserve_handle_or_err(
        handle_providers: &TypeIdHashMap<AssetHandleProvider>,
        type_id: TypeId,
    ) -> Result<Arc<StrongHandle>, GetOrCreateHandleError> {
        let Some(handle_provider) = handle_providers.get(&type_id) else {
            return Err(GetOrCreateHandleError::MissingHandleProvider(type_id));
        };
        let handle = handle_provider.reserve_handle();
        match handle {
            UntypedHandle::Strong(strong) => Ok(strong),
            // Reserving a handle always produces a strong handle.
            UntypedHandle::Uuid { .. } => unreachable!(),
        }
    }
}

/// Info about a normal typed load.
struct TypedLoadInfo {
    /// The info about the handle for this load.
    handle_info: HandleInfo,
    /// The asset path this handle is for.
    path: AssetPath<'static>,
    /// Whether we've issued a load request for this asset.
    requested_load: bool,
    /// The key into [`AssetInfos::load_state_info`] for the load state of this asset.
    load_state_key: LoadStateKey,
}

/// Info about a normal untyped load.
struct UntypedLoadInfo {
    /// The info about the handle for this load.
    handle_info: HandleInfo,
    /// The asset path this handle is for.
    path: AssetPath<'static>,
    /// Whether we've issued a load request for this asset.
    requested_load: bool,
    /// The key into [`AssetInfos::load_state_info`] for the load state of this asset.
    load_state_key: LoadStateKey,
}

/// Info about loading a folder.
struct LoadFolderInfo {
    /// The info about the handle for this load.
    handle_info: HandleInfo,
    /// The asset path of the folder this handle is for.
    path: AssetPath<'static>,
    /// The task loading this folder.
    ///
    /// We never read from this, but if this info gets dropped, the task is also implicitly
    /// cancelled.
    task: Option<Task<()>>,
    /// The key into [`AssetInfos::load_state_info`] for the load state of this asset.
    load_state_key: LoadStateKey,
}

/// Info about adding an asset.
struct AddAssetInfo {
    /// The handle that we can try to upgrade.
    ///
    /// Note: Unlike the other load types, we don't try to "recover" these assets (since unlike the
    /// others, it doesn't have a canonical "source" like a file path).
    handle: Weak<StrongHandle>,
    /// The task that will add this asset.
    ///
    /// We never read from this, but if this info gets dropped, the task is also implicitly
    /// cancelled.
    task: Option<Task<()>>,
    /// The key into [`AssetInfos::load_state_info`] for the load state of this asset.
    load_state_key: LoadStateKey,
}

impl AssetInfos {
    /// Creates a new instance from the loaders that will be used for loading assets.
    pub(crate) fn new(loaders: Arc<RwLock<AssetLoaders>>) -> Self {
        Self {
            path_to_type_to_typed_load: Default::default(),
            path_to_untyped_load: Default::default(),
            path_to_load_folder: Default::default(),
            asset_index_to_info_key: Default::default(),
            typed_load_info: Default::default(),
            untyped_load_info: Default::default(),
            load_folder_info: Default::default(),
            add_asset_info: Default::default(),
            load_state_infos: Default::default(),
            handle_providers: Default::default(),
            loader: FileLoader::new(loaders),
        }
    }

    /// Registers the given asset type for loading.
    pub(crate) fn register_asset_type<A: Asset>(&mut self, handle_provider: AssetHandleProvider) {
        self.load_state_infos.register_asset_type::<A>();
        self.handle_providers
            .entry(TypeId::of::<A>())
            .or_insert(handle_provider);
    }

    /// Gets the handle for a typed load, possibly creating the handle if it doesn't exist.
    pub(crate) fn get_typed_load_handle(
        &mut self,
        path: &AssetPath<'static>,
        type_id: TypeId,
        mode: HandleLoadingMode,
        meta_transform: Option<MetaTransform>,
    ) -> Result<UntypedHandle, GetOrCreateHandleError> {
        let (typed_load_info, strong_handle) = match self
            .path_to_type_to_typed_load
            .entry_ref(path)
            .or_default()
            .entry(type_id)
        {
            Entry::Occupied(entry) => {
                let typed_load_info = self
                    .typed_load_info
                    .get_mut(*entry.get())
                    // Unwrap is safe, since we always remove the corresponding path -> type -> key
                    // entry whenever we remove a typed load entry.
                    .unwrap();

                let strong_handle = typed_load_info
                    .handle_info
                    .upgrade(&self.handle_providers, path);

                (typed_load_info, strong_handle)
            }
            Entry::Vacant(entry) => {
                let (strong, handle_info) =
                    HandleInfo::new(&self.handle_providers, type_id, path.clone())?;

                let load_state_key = self
                    .load_state_infos
                    .create_load_state_info(strong.get_erased_index());
                let typed_load_key = self.typed_load_info.insert(TypedLoadInfo {
                    handle_info,
                    path: path.clone(),
                    requested_load: false,
                    load_state_key,
                });
                entry.insert(typed_load_key);

                self.asset_index_to_info_key.insert(
                    strong.get_erased_index(),
                    InfoKey::TypedLoad(typed_load_key),
                );
                (
                    // Unwrap is safe. We just inserted it!
                    self.typed_load_info.get_mut(typed_load_key).unwrap(),
                    strong,
                )
            }
        };

        match mode {
            HandleLoadingMode::NotLoading => {}
            HandleLoadingMode::Request => {
                if !typed_load_info.requested_load {
                    typed_load_info.requested_load = true;
                    self.load_state_infos
                        .set_loading(typed_load_info.load_state_key);
                    self.loader.record_asset_interest(
                        path.clone(),
                        InterestedAsset::Typed(strong_handle.get_erased_index()),
                        meta_transform,
                        // TODO: Propagate this.
                        false,
                    );
                }
            }
        }

        Ok(UntypedHandle::Strong(strong_handle))
    }

    /// Gets the handle for an untyped load, possibly creating the handle if it doesn't exist.
    pub(crate) fn get_untyped_load_handle(
        &mut self,
        path: &AssetPath<'static>,
        mode: HandleLoadingMode,
        meta_transform: Option<MetaTransform>,
    ) -> Result<Handle<LoadedUntypedAsset>, GetOrCreateHandleError> {
        const TYPE_ID: TypeId = TypeId::of::<LoadedUntypedAsset>();
        let (untyped_load_info, strong_handle) = match self.path_to_untyped_load.entry_ref(path) {
            EntryRef::Occupied(entry) => {
                let untyped_load_info = self
                    .untyped_load_info
                    .get_mut(*entry.get())
                    // Unwrap is safe, since we always remove the corresponding path -> type -> key
                    // entry whenever we remove a typed load entry.
                    .unwrap();

                let strong_handle = untyped_load_info
                    .handle_info
                    .upgrade(&self.handle_providers, path);

                (untyped_load_info, strong_handle)
            }
            EntryRef::Vacant(entry) => {
                let (strong, handle_info) =
                    HandleInfo::new(&self.handle_providers, TYPE_ID, path.clone())?;

                let load_state_key = self
                    .load_state_infos
                    .create_load_state_info(strong.get_erased_index());
                let untyped_load_key = self.untyped_load_info.insert(UntypedLoadInfo {
                    handle_info,
                    path: path.clone(),
                    requested_load: false,
                    load_state_key,
                });
                entry.insert(untyped_load_key);

                self.asset_index_to_info_key.insert(
                    strong.get_erased_index(),
                    InfoKey::UntypedLoad(untyped_load_key),
                );
                (
                    // Unwrap is safe. We just inserted it!
                    self.untyped_load_info.get_mut(untyped_load_key).unwrap(),
                    strong,
                )
            }
        };

        match mode {
            HandleLoadingMode::NotLoading => {}
            HandleLoadingMode::Request => {
                if !untyped_load_info.requested_load {
                    untyped_load_info.requested_load = true;
                    self.load_state_infos
                        .set_loading(untyped_load_info.load_state_key);
                    self.loader.record_asset_interest(
                        path.clone(),
                        InterestedAsset::Untyped(strong_handle.index),
                        meta_transform,
                        // TODO: Propagate this.
                        false,
                    );
                }
            }
        }

        Ok(Handle::Strong(strong_handle))
    }

    /// Gets the handle for loading a folder, possibly creating the handle if it doesn't exist.
    pub(crate) fn get_load_folder_handle(
        &mut self,
        path: &AssetPath<'static>,
    ) -> Result<Handle<LoadedFolder>, GetOrCreateHandleError> {
        const TYPE_ID: TypeId = TypeId::of::<LoadedFolder>();
        match self.path_to_load_folder.entry_ref(path) {
            EntryRef::Occupied(entry) => {
                let load_folder_info = self
                    .load_folder_info
                    .get_mut(*entry.get())
                    // Unwrap is safe, since we always remove the corresponding path -> type -> key
                    // entry whenever we remove a typed load entry.
                    .unwrap();

                let strong_handle = load_folder_info
                    .handle_info
                    .upgrade(&self.handle_providers, path);

                Ok(Handle::Strong(strong_handle))
            }
            EntryRef::Vacant(entry) => {
                let (strong, handle_info) =
                    HandleInfo::new(&self.handle_providers, TYPE_ID, path.clone())?;

                let task = IoTaskPool::get().spawn(async move {
                    // TODO: Do the folder load.
                });

                let load_state_key = self
                    .load_state_infos
                    .create_load_state_info(strong.get_erased_index());
                let load_folder_key = self.load_folder_info.insert(LoadFolderInfo {
                    handle_info,
                    path: path.clone(),
                    task: Some(task),
                    load_state_key,
                });
                entry.insert(load_folder_key);

                self.load_state_infos.set_loading(load_state_key);
                self.asset_index_to_info_key.insert(
                    strong.get_erased_index(),
                    InfoKey::LoadFolder(load_folder_key),
                );

                Ok(Handle::Strong(strong))
            }
        }
    }

    /// Creates a handle for an asset of type `A`, which will be populated by `future`.
    pub(crate) fn create_add_asset_handle<
        A: Asset,
        E: core::error::Error + Send + Sync + 'static,
    >(
        &mut self,
        future: impl Future<Output = Result<A, E>>,
    ) -> Result<Handle<A>, GetOrCreateHandleError> {
        let type_id = TypeId::of::<A>();
        let Some(handle_provider) = self.handle_providers.get(&type_id) else {
            return Err(GetOrCreateHandleError::MissingHandleProvider(type_id));
        };
        let handle = handle_provider.reserve_handle();
        let strong = match &handle {
            UntypedHandle::Strong(strong) => strong,
            // reserve_handle always returns a strong variant.
            UntypedHandle::Uuid { .. } => unreachable!(),
        };

        let task: Task<()> = {
            IoTaskPool::get().spawn(async move {
                let _ = future;
                // TODO: Actually run the load here.
            })
        };

        let load_state_key = self
            .load_state_infos
            .create_load_state_info(strong.get_erased_index());
        let add_asset_key = self.add_asset_info.insert(AddAssetInfo {
            handle: Arc::downgrade(strong),
            task: Some(task),
            load_state_key,
        });

        self.asset_index_to_info_key
            .insert(strong.get_erased_index(), InfoKey::AddAsset(add_asset_key));
        Ok(handle.typed_unchecked())
    }

    /// Gets the handle for `index`.
    ///
    /// This does **not** create a new handle if it is missing, but it **can** restore a handle that
    /// was dropped.
    pub(crate) fn get_index_handle(&mut self, index: ErasedAssetIndex) -> Option<UntypedHandle> {
        let info_key = *self.asset_index_to_info_key.get(&index)?;
        let strong = match info_key {
            InfoKey::TypedLoad(typed_load) => {
                let typed_load = self.typed_load_info.get_mut(typed_load).unwrap();
                typed_load
                    .handle_info
                    .upgrade(&self.handle_providers, &typed_load.path)
            }
            InfoKey::UntypedLoad(untyped_load) => {
                let untyped_load = self.untyped_load_info.get_mut(untyped_load).unwrap();
                untyped_load
                    .handle_info
                    .upgrade(&self.handle_providers, &untyped_load.path)
            }
            InfoKey::LoadFolder(load_folder) => {
                let load_folder = self.load_folder_info.get_mut(load_folder).unwrap();
                load_folder
                    .handle_info
                    .upgrade(&self.handle_providers, &load_folder.path)
            }
            InfoKey::AddAsset(add_asset) => {
                let add_asset = self.add_asset_info.get(add_asset).unwrap();
                add_asset.handle.upgrade()?
            }
        };
        Some(UntypedHandle::Strong(strong))
    }

    /// Returns whether there is an entry for `index`.
    pub(crate) fn contains_index(&self, index: ErasedAssetIndex) -> bool {
        self.asset_index_to_info_key.contains_key(&index)
    }

    /// Returns an iterator over the asset indices that load this file path.
    pub(crate) fn get_path_indices<'a>(
        &self,
        path: &AssetPath<'a>,
    ) -> impl Iterator<Item = ErasedAssetIndex> + use<'a> {
        todo!();
        [].into_iter()
    }

    /// Returns an iterator over the handles that load this file path.
    pub(crate) fn get_path_handles<'a>(
        &mut self,
        path: &AssetPath<'a>,
    ) -> impl Iterator<Item = UntypedHandle> {
        todo!();
        [].into_iter()
    }

    /// Returns the handle for the typed load of the given path and type ID.
    ///
    /// Note: untyped loads and folder loads are **not** included.
    pub(crate) fn get_path_and_type_id_handle(
        &mut self,
        path: &AssetPath<'_>,
        type_id: TypeId,
    ) -> Option<UntypedHandle> {
        let type_to_typed_load = self.path_to_type_to_typed_load.get(path)?;
        let typed_load = *type_to_typed_load.get(&type_id)?;
        let typed_load = self.typed_load_info.get_mut(typed_load).unwrap();

        Some(UntypedHandle::Strong(
            typed_load
                .handle_info
                .upgrade(&self.handle_providers, &typed_load.path),
        ))
    }

    /// Gets the path for the given `index`.
    pub(crate) fn get_path(&self, index: ErasedAssetIndex) -> Option<&AssetPath<'static>> {
        let info_key = *self.asset_index_to_info_key.get(&index)?;
        match info_key {
            InfoKey::TypedLoad(typed_load) => {
                let typed_load = self.typed_load_info.get(typed_load).unwrap();
                Some(&typed_load.path)
            }
            InfoKey::UntypedLoad(untyped_load) => {
                let untyped_load = self.untyped_load_info.get(untyped_load).unwrap();
                Some(&untyped_load.path)
            }
            InfoKey::LoadFolder(load_folder) => {
                let load_folder = self.load_folder_info.get(load_folder).unwrap();
                Some(&load_folder.path)
            }
            InfoKey::AddAsset(_) => None,
        }
    }

    /// Gets the load state for `asset_index`.
    ///
    /// Returns [`None`] if `asset_index` is not tracked by this instance.
    pub(crate) fn get_load_states(
        &self,
        asset_index: ErasedAssetIndex,
    ) -> Option<(
        &LoadState,
        &DependencyLoadState,
        &RecursiveDependencyLoadState,
    )> {
        let info_key = *self.asset_index_to_info_key.get(&asset_index)?;
        let load_state_key = self.get_load_state_key_from_info_key(info_key);
        Some(self.load_state_infos.get_load_states(load_state_key))
    }

    /// Gets the [`LoadStateKey`] from the `info_key` entry.
    ///
    /// Panics if `info_key` is invalid.
    // PERF: We could instead just store the `LoadStateKey` redundantly in `asset_index_to_info_key`
    fn get_load_state_key_from_info_key(&self, info_key: InfoKey) -> LoadStateKey {
        match info_key {
            InfoKey::TypedLoad(typed_load) => {
                let typed_load = self.typed_load_info.get(typed_load).unwrap();
                typed_load.load_state_key
            }
            InfoKey::UntypedLoad(untyped_load) => {
                let untyped_load = self.untyped_load_info.get(untyped_load).unwrap();
                untyped_load.load_state_key
            }
            InfoKey::LoadFolder(load_folder) => {
                let load_folder = self.load_folder_info.get(load_folder).unwrap();
                load_folder.load_state_key
            }
            InfoKey::AddAsset(add_asset) => {
                let add_asset = self.add_asset_info.get(add_asset).unwrap();
                add_asset.load_state_key
            }
        }
    }

    /// Get the stats of file loads.
    pub(crate) fn get_load_stats(&self) -> &FileLoadStats {
        self.loader.stats()
    }

    /// Polls the current load state of `asset_index`.
    ///
    /// If the load state of the `key` is still loading, return [`PartialPoll::AlreadyPending`] or
    /// [`PartialPoll::PendingNeedsWaker`].
    ///
    /// Note: this **does not** return [`Poll`]. Instead, it returns [`PartialPoll`]. This allows us
    /// to split the polling part from the waker writing part.
    pub(crate) fn poll_for_loaded(
        &self,
        waker: &Waker,
        asset_index: ErasedAssetIndex,
    ) -> PartialPoll<Result<(), WaitForAssetError>> {
        let Some(info_key) = self.asset_index_to_info_key.get(&asset_index).copied() else {
            return PartialPoll::Ready(Err(WaitForAssetError::NotLoaded));
        };
        let load_state_key = self.get_load_state_key_from_info_key(info_key);
        self.load_state_infos.poll_for_loaded(waker, load_state_key)
    }

    /// Attempts to store `waker` in the entry for `asset_index`.
    ///
    /// This should only be called if [`Self::poll_for_loaded`] returned
    /// [`PartialPoll::PendingNeedsWaker`].
    pub(crate) fn store_waker(
        &mut self,
        waker: &Waker,
        asset_index: ErasedAssetIndex,
    ) -> Poll<Result<(), WaitForAssetError>> {
        // We have to do this whole dance again, because this entry might have been deleted between
        // the calls to `poll_for_loaded` and this function.
        let Some(info_key) = self.asset_index_to_info_key.get(&asset_index).copied() else {
            return Poll::Ready(Err(WaitForAssetError::NotLoaded));
        };
        let load_state_key = self.get_load_state_key_from_info_key(info_key);
        self.load_state_infos.store_waker(waker, load_state_key)
    }

    /// Reloads the given `file_path` explicitly.
    pub(crate) fn reload<'a>(
        &mut self,
        file_path: &(AssetSourceId<'static>, CowArc<'static, Path>),
    ) {
        self.loader.reload_file(&file_path, /*meta_changed=*/ false);
    }

    /// Updates the state to account for the handle for `asset_index` being dropped.
    ///
    /// Returns `true` if the asset should actually be dropped.
    pub(crate) fn process_handle_drop(&mut self, asset_index: ErasedAssetIndex) -> bool {
        let Entry::Occupied(entry) = self.asset_index_to_info_key.entry(asset_index) else {
            // Either the asset was already dropped, it doesn't exist, or it isn't managed by the
            // asset server (most likely). None of these cases should result in a removal from the
            // Assets collection.
            return false;
        };

        match *entry.get() {
            InfoKey::TypedLoad(key) => {
                // Unwrap is safe since we always remove the corresponding `asset_index_to_info_key`
                // entry whenever we remove the `typed_load_info` entry.
                let typed_load_info = self.typed_load_info.get_mut(key).unwrap();
                if !typed_load_info.handle_info.handle_drop() {
                    return false;
                }

                entry.remove();
                // Unwrap is safe since we just accessed this value.
                // Destructure here so we make sure to handle all the fields.
                let TypedLoadInfo {
                    // We already handled the drop above.
                    handle_info: _,
                    path,
                    requested_load,
                    load_state_key,
                } = self.typed_load_info.remove(key).unwrap();
                self.load_state_infos.remove_load_state(load_state_key);

                let EntryRef::Occupied(mut path_entry) =
                    self.path_to_type_to_typed_load.entry_ref(&path)
                else {
                    // Panic is safe since we know `path_to_type_to_typed_load` was in sync with
                    // `asset_index_to_info_key`.
                    panic!();
                };

                // Panic is safe since we know `path_to_type_to_asset_index` was in sync with
                // `asset_index_to_asset_info`.
                path_entry.get_mut().remove(&asset_index.type_id).unwrap();

                if path_entry.get().is_empty() {
                    // Release the path (so we aren't holding the AssetPath forever).
                    path_entry.remove();
                }

                if requested_load {
                    self.loader
                        .remove_asset_interest(path, InterestedAsset::Typed(asset_index));
                }
            }
            InfoKey::UntypedLoad(key) => {
                // Unwrap is safe since we always remove the corresponding `asset_index_to_info_key`
                // entry whenever we remove the `untyped_load_info` entry.
                let untyped_load_info = self.untyped_load_info.get_mut(key).unwrap();
                if !untyped_load_info.handle_info.handle_drop() {
                    return false;
                }

                entry.remove();
                // Unwrap is safe since we just accessed this value.
                // Destructure here so we make sure to handle all the fields.
                let UntypedLoadInfo {
                    // We already handled the drop above.
                    handle_info: _,
                    path,
                    requested_load,
                    load_state_key,
                } = self.untyped_load_info.remove(key).unwrap();
                self.load_state_infos.remove_load_state(load_state_key);
                self.path_to_untyped_load.remove(&path);

                if requested_load {
                    self.loader
                        .remove_asset_interest(path, InterestedAsset::Untyped(asset_index.index));
                }
            }
            InfoKey::LoadFolder(key) => {
                // Unwrap is safe since we always remove the corresponding `asset_index_to_info_key`
                // entry whenever we remove the `load_folder_info` entry.
                let load_folder_info = self.load_folder_info.get_mut(key).unwrap();
                if !load_folder_info.handle_info.handle_drop() {
                    return false;
                }

                entry.remove();
                // Unwrap is safe since we just accessed this value.
                // Destructure here so we make sure to handle all the fields.
                let LoadFolderInfo {
                    // We already handled the drop above.
                    handle_info: _,
                    // Just drop the task. This will automatically cancel it.
                    task: _,
                    path,
                    load_state_key,
                } = self.load_folder_info.remove(key).unwrap();
                self.load_state_infos.remove_load_state(load_state_key);
                self.path_to_load_folder.remove(&path);
            }
            InfoKey::AddAsset(key) => {
                entry.remove();
                // Unwrap is safe since we always remove the corresponding `asset_index_to_info_key`
                // entry whenever we remove the `add_asset_info` entry.
                let AddAssetInfo {
                    // The handle was dropped. This Weak is useless.
                    handle: _,
                    // Just drop the task. This will automatically cancel it.
                    task: _,
                    load_state_key,
                } = self.add_asset_info.remove(key).unwrap();
                self.load_state_infos.remove_load_state(load_state_key);
            }
        }

        true
    }
}

pub(crate) enum HandleLoadingMode {
    NotLoading,
    Request,
}

#[derive(Clone, Copy, Debug, Error)]
enum GetOrCreateHandleError {
    #[error("no handle provider registered for type {0:?}")]
    MissingHandleProvider(TypeId),
}
