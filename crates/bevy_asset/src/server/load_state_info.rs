use core::{
    any::TypeId,
    debug_assert_matches,
    marker::PhantomData,
    task::{Poll, Waker},
};

use alloc::{sync::Arc, vec::Vec};
use bevy_ecs::world::World;
use bevy_platform::collections::HashSet;
use bevy_utils::TypeIdHashMap;
use slotmap::{new_key_type, SlotMap};

use crate::{
    Asset, AssetEvent, AssetId, AssetIndex, AssetLoadError, AssetLoadFailedEvent, AssetPath,
    DependencyLoadState, ErasedAssetIndex, LoadState, RecursiveDependencyLoadState,
    WaitForAssetError,
};

/// Struct to manage the load states of assets.
///
/// This struct just gives a separation between the load states and the rest of the [`AssetInfos`].
#[derive(Default)]
pub(crate) struct LoadStateInfos {
    /// The info about each asset.
    infos: SlotMap<LoadStateKey, LoadStateInfo>,
    /// Functions for writing [`AssetEvent`] messages.
    message_writers: TypeIdHashMap<MessageWriters>,
}

struct MessageWriters {
    /// Writes the [`AssetEvent::LoadedWithDependencies`] message.
    loaded_with_dependencies: fn(&mut World, AssetIndex),
    /// Writes the [`AssetLoadFailedEvent`] message.
    failed: fn(&mut World, AssetIndex, AssetPath<'static>, AssetLoadError),
}

impl MessageWriters {
    fn new<A: Asset>() -> Self {
        Self {
            loaded_with_dependencies: |world, index| {
                world.write_message(AssetEvent::<A>::LoadedWithDependencies {
                    id: AssetId::Index {
                        index,
                        marker: PhantomData,
                    },
                });
            },
            failed: |world, index, path, error| {
                world.write_message(AssetLoadFailedEvent::<A> {
                    id: AssetId::Index {
                        index,
                        marker: PhantomData,
                    },
                    path,
                    error,
                });
            },
        }
    }
}

new_key_type! {
    /// Key for [`LoadStateInfo`].
    pub(crate) struct LoadStateKey;
}

/// Info about how an asset is loading.
struct LoadStateInfo {
    /// The ID of the asset.
    asset_index: ErasedAssetIndex,
    /// The load state of this asset.
    load_state: LoadState,
    /// The load state of this asset and its direct dependencies.
    dep_load_state: DependencyLoadState,
    /// The load state of this asset and all its transitive dependencies.
    rec_dep_load_state: RecursiveDependencyLoadState,
    /// The dependencies of this asset that are still loading.
    loading_dependencies: HashSet<LoadStateKey>,
    /// The dependencies of this asset that have failed to load.
    failed_dependencies: HashSet<LoadStateKey>,
    /// The transitive dependencies of this asset that are still loading.
    loading_rec_dependencies: HashSet<LoadStateKey>,
    /// The transitive dependencies of this asset that have failed to load.
    failed_rec_dependencies: HashSet<LoadStateKey>,
    /// The dependents waiting for this asset to load.
    dependents_waiting_on_load: HashSet<LoadStateKey>,
    /// The transitive dependents waiting for this asset to load.
    dependents_waiting_on_recursive_dep_load: HashSet<LoadStateKey>,
    /// The wakers for futures that are waiting on this asset to load.
    waiting_tasks: Vec<Waker>,
}

impl LoadStateInfo {
    fn new(asset_index: ErasedAssetIndex) -> Self {
        Self {
            asset_index,
            load_state: LoadState::NotLoaded,
            dep_load_state: DependencyLoadState::NotLoaded,
            rec_dep_load_state: RecursiveDependencyLoadState::NotLoaded,
            loading_dependencies: Default::default(),
            failed_dependencies: Default::default(),
            loading_rec_dependencies: Default::default(),
            failed_rec_dependencies: Default::default(),
            dependents_waiting_on_load: Default::default(),
            dependents_waiting_on_recursive_dep_load: Default::default(),
            waiting_tasks: Default::default(),
        }
    }
}

impl LoadStateInfos {
    /// Creates a new LoadStateInfo and stores it.
    pub(crate) fn create_load_state_info(&mut self, asset_index: ErasedAssetIndex) -> LoadStateKey {
        self.infos.insert(LoadStateInfo::new(asset_index))
    }

    /// Registers an asset of type `A`.
    pub(crate) fn register_asset_type<A: Asset>(&mut self) {
        self.message_writers
            .entry(TypeId::of::<A>())
            .or_insert_with(|| MessageWriters::new::<A>());
    }

    /// Gets the load state for the given `key`.
    ///
    /// Panics if `key` is invalid.
    pub(crate) fn get_load_states(
        &self,
        key: LoadStateKey,
    ) -> (
        &LoadState,
        &DependencyLoadState,
        &RecursiveDependencyLoadState,
    ) {
        let info = self.infos.get(key).unwrap();
        (
            &info.load_state,
            &info.dep_load_state,
            &info.rec_dep_load_state,
        )
    }

    /// Marks the [`LoadStateInfo`] for `key` as loading.
    ///
    /// Panics if `key` is invalid.
    pub(crate) fn set_loading(&mut self, key: LoadStateKey) {
        let load_state_info = self.infos.get_mut(key).unwrap();
        debug_assert_matches!(load_state_info.load_state, LoadState::NotLoaded);
        load_state_info.load_state = LoadState::Loading;
        load_state_info.dep_load_state = DependencyLoadState::Loading;
        load_state_info.rec_dep_load_state = RecursiveDependencyLoadState::Loading;
    }

    /// Marks the [`LoadStateInfo`] for `key` as loaded, and updates the states of all dependents to
    /// match.
    ///
    /// If any dependency key is invalid, it will silently be treated as permanently `NotLoaded`.
    ///
    /// Panics if `key` is invalid.
    pub(crate) fn set_loaded(
        &mut self,
        key: LoadStateKey,
        dependencies: impl Iterator<Item = LoadStateKey>,
    ) {
        let mut loading_dependencies = HashSet::new();
        let mut failed_dependencies = HashSet::new();
        let mut dep_error = None;
        let mut loading_rec_dependencies = HashSet::new();
        let mut failed_rec_dependencies = HashSet::new();
        let mut rec_dep_error = None;
        for dependency in dependencies {
            let Some(dependency_state) = self.infos.get_mut(dependency) else {
                // TODO: Follow whatever https://github.com/bevyengine/bevy/pull/27033 does.
                loading_dependencies.insert(dependency);
                loading_rec_dependencies.insert(dependency);
                continue;
            };
            match dependency_state.rec_dep_load_state {
                RecursiveDependencyLoadState::Loading | RecursiveDependencyLoadState::NotLoaded => {
                    dependency_state
                        .dependents_waiting_on_recursive_dep_load
                        .insert(key);
                    loading_rec_dependencies.insert(dependency);
                }
                RecursiveDependencyLoadState::Loaded => {
                    // Do nothing. We don't need to wait for any recursive load here.
                }
                RecursiveDependencyLoadState::Failed(ref error) => {
                    if rec_dep_error.is_none() {
                        rec_dep_error = Some(error.clone());
                    }
                    failed_rec_dependencies.insert(dependency);
                }
            }
            match dependency_state.load_state {
                LoadState::Loading | LoadState::NotLoaded => {
                    dependency_state.dependents_waiting_on_load.insert(key);
                    loading_dependencies.insert(dependency);
                }
                LoadState::Loaded => {
                    // Do nothing. We don't need to wait for any dependency load here.
                }
                LoadState::Failed(ref error) => {
                    if dep_error.is_none() {
                        dep_error = Some(error.clone());
                    }
                    failed_dependencies.insert(dependency);
                }
            }
        }

        let dep_load_state = match (loading_dependencies.len(), failed_dependencies.len()) {
            (0, 0) => DependencyLoadState::Loaded,
            (_, 0) => DependencyLoadState::Loading,
            (_, _) => DependencyLoadState::Failed(dep_error.unwrap()),
        };
        let rec_dep_load_state = match (
            loading_rec_dependencies.len(),
            failed_rec_dependencies.len(),
        ) {
            // TODO: Send a LoadedWithDependencies message.
            (0, 0) => RecursiveDependencyLoadState::Loaded,
            (_, 0) => RecursiveDependencyLoadState::Loading,
            (_, _) => RecursiveDependencyLoadState::Failed(rec_dep_error.unwrap()),
        };

        let load_state_info = self.infos.get_mut(key).unwrap();
        load_state_info.load_state = LoadState::Loaded;
        load_state_info.dep_load_state = dep_load_state;
        load_state_info.rec_dep_load_state = rec_dep_load_state.clone();
        load_state_info.loading_dependencies = loading_dependencies;
        load_state_info.failed_dependencies = failed_dependencies;
        load_state_info.loading_rec_dependencies = loading_rec_dependencies;
        load_state_info.failed_rec_dependencies = failed_rec_dependencies;
        let dependents_waiting_on_load =
            core::mem::take(&mut load_state_info.dependents_waiting_on_load);
        let dependents_waiting_on_recursive_dep_load =
            if load_state_info.rec_dep_load_state.is_loaded()
                || load_state_info.rec_dep_load_state.is_failed()
            {
                // Only take the recursive dependents if we actually finished resolving our
                // recursive dependencies.
                Some(core::mem::take(
                    &mut load_state_info.dependents_waiting_on_recursive_dep_load,
                ))
            } else {
                None
            };

        for dependent in dependents_waiting_on_load {
            // TODO: Follow whatever https://github.com/bevyengine/bevy/pull/27033 does.
            let Some(dependent) = self.infos.get_mut(dependent) else {
                continue;
            };
            dependent.loading_dependencies.remove(&key);
            if dependent.loading_dependencies.is_empty() && !dependent.dep_load_state.is_failed() {
                dependent.dep_load_state = DependencyLoadState::Loaded;
            }
        }

        if let Some(dependents_waiting_on_recursive_dep_load) =
            dependents_waiting_on_recursive_dep_load
        {
            match rec_dep_load_state {
                RecursiveDependencyLoadState::Loaded => {
                    for dependent in dependents_waiting_on_recursive_dep_load {
                        self.propagate_loaded_state(key, dependent);
                    }
                }
                RecursiveDependencyLoadState::Failed(error) => {
                    for dependent in dependents_waiting_on_recursive_dep_load {
                        self.propagate_failed_state(key, dependent, &error);
                    }
                }
                RecursiveDependencyLoadState::NotLoaded | RecursiveDependencyLoadState::Loading => {
                    // We only set `dependents_waiting_on_recursive_dep_load` to `Some` if we're
                    // loaded or failed.
                    unreachable!()
                }
            }
        }
    }

    /// Marks the [`LoadStateInfo`] for `key` as failed, and updates the states of all dependents to
    /// match.
    ///
    /// Panics if `key` is invalid.
    pub(crate) fn set_failed(&mut self, key: LoadStateKey, error: Arc<AssetLoadError>) {
        let info = self.infos.get_mut(key).unwrap();

        info.load_state = LoadState::Failed(error.clone());
        info.dep_load_state = DependencyLoadState::Failed(error.clone());
        info.rec_dep_load_state = RecursiveDependencyLoadState::Failed(error.clone());
        for waker in info.waiting_tasks.drain(..) {
            waker.wake();
        }

        let dependents_waiting_on_load = core::mem::take(&mut info.dependents_waiting_on_load);
        let dependents_waiting_on_recursive_dep_load =
            core::mem::take(&mut info.dependents_waiting_on_recursive_dep_load);

        for dependent in dependents_waiting_on_load {
            let Some(dependent) = self.infos.get_mut(dependent) else {
                continue;
            };
            dependent.loading_dependencies.remove(&key);
            dependent.failed_dependencies.insert(key);
            // don't overwrite DependencyLoadState if already failed to preserve first error.
            if !dependent.dep_load_state.is_failed() {
                dependent.dep_load_state = DependencyLoadState::Failed(error.clone());
            }
        }

        for dependent in dependents_waiting_on_recursive_dep_load {
            self.propagate_failed_state(key, dependent, &error);
        }
    }

    /// Polls the current load state of `key`.
    ///
    /// If the load state of the `key` is still loading, return [`PartialPoll::AlreadyPending`] or
    /// [`PartialPoll::PendingNeedsWaker`].
    ///
    /// Note: this **does not** return [`Poll`]. Instead, it returns [`PartialPoll`]. This allows us
    /// to split the polling part from the waker writing part.
    ///
    /// Panics if `key` is invalid.
    pub(crate) fn poll_for_loaded(
        &self,
        waker: &Waker,
        key: LoadStateKey,
    ) -> PartialPoll<Result<(), WaitForAssetError>> {
        let info = self.infos.get(key).unwrap();

        match (&info.load_state, &info.rec_dep_load_state) {
            (LoadState::Loaded, RecursiveDependencyLoadState::Loaded) => PartialPoll::Ready(Ok(())),
            // Return an error immediately if the asset is not in the process of loading
            (LoadState::NotLoaded, _) => PartialPoll::Ready(Err(WaitForAssetError::NotLoaded)),
            // If the asset is loading, leave our waker behind
            (LoadState::Loading, _)
            | (_, RecursiveDependencyLoadState::Loading)
            | (LoadState::Loaded, RecursiveDependencyLoadState::NotLoaded) => {
                // Check if our waker is already there
                let has_waker = info
                    .waiting_tasks
                    .iter()
                    .any(|waiting_waker| waiting_waker.will_wake(waker));

                if has_waker {
                    return PartialPoll::AlreadyPending;
                } else {
                    return PartialPoll::PendingNeedsWaker;
                }
            }
            (LoadState::Failed(error), _) => {
                PartialPoll::Ready(Err(WaitForAssetError::Failed(error.clone())))
            }
            (_, RecursiveDependencyLoadState::Failed(error)) => {
                PartialPoll::Ready(Err(WaitForAssetError::DependencyFailed(error.clone())))
            }
        }
    }

    /// Attempts to store `waker` in the entry for `key`.
    ///
    /// This should only be called if [`Self::poll_for_loaded`] returned
    /// [`PartialPoll::PendingNeedsWaker`].
    ///
    /// Panics if `key` is invalid.
    pub(crate) fn store_waker(
        &mut self,
        waker: &Waker,
        key: LoadStateKey,
    ) -> Poll<Result<(), WaitForAssetError>> {
        let info = self.infos.get_mut(key).unwrap();

        // If the load state changed while reacquiring the lock, immediately
        // reawaken the task
        let is_loading = matches!(
            (&info.load_state, &info.rec_dep_load_state),
            (LoadState::Loading, _)
                | (_, RecursiveDependencyLoadState::Loading)
                | (LoadState::Loaded, RecursiveDependencyLoadState::NotLoaded)
        );

        if !is_loading {
            // Try the poll again.
            waker.wake_by_ref();
        } else {
            // Leave our waker behind
            info.waiting_tasks.push(waker.clone());
        }

        Poll::Pending
    }

    /// Removes the load state for `key`.
    ///
    /// Panics if `key` is invalid.
    pub(crate) fn remove_load_state(&mut self, key: LoadStateKey) {
        self.infos.remove(key).unwrap();
        // TODO: Should we remove all our back links?
    }

    /// Recursively propagates loaded state up the dependency tree.
    fn propagate_loaded_state(&mut self, loaded_key: LoadStateKey, waiting_key: LoadStateKey) {
        let Some(info) = self.infos.get_mut(waiting_key) else {
            return;
        };
        let dependents_waiting_on_rec_load = {
            info.loading_rec_dependencies.remove(&loaded_key);
            if info.loading_rec_dependencies.is_empty() && info.failed_rec_dependencies.is_empty() {
                info.rec_dep_load_state = RecursiveDependencyLoadState::Loaded;
                if info.load_state.is_loaded() {
                    // TODO: Send LoadedWithDependencies.
                }
                Some(core::mem::take(
                    &mut info.dependents_waiting_on_recursive_dep_load,
                ))
            } else {
                None
            }
        };

        if let Some(dependents_waiting_on_rec_load) = dependents_waiting_on_rec_load {
            for dep_id in dependents_waiting_on_rec_load {
                self.propagate_loaded_state(waiting_key, dep_id);
            }
        }
    }

    /// Recursively propagates failed state up the dependency tree
    fn propagate_failed_state(
        &mut self,
        failed_key: LoadStateKey,
        waiting_key: LoadStateKey,
        error: &Arc<AssetLoadError>,
    ) {
        let Some(info) = self.infos.get_mut(waiting_key) else {
            return;
        };
        info.loading_rec_dependencies.remove(&failed_key);
        info.failed_rec_dependencies.insert(failed_key);
        info.rec_dep_load_state = RecursiveDependencyLoadState::Failed(error.clone());
        let dependents_waiting_on_recursive_dep_load =
            core::mem::take(&mut info.dependents_waiting_on_recursive_dep_load);

        for dep_key in dependents_waiting_on_recursive_dep_load {
            self.propagate_failed_state(waiting_key, dep_key, error);
        }
    }
}

pub(crate) enum PartialPoll<T> {
    AlreadyPending,
    PendingNeedsWaker,
    Ready(T),
}
