use core::marker::PhantomData;
use std::ops::DerefMut;

use crate::sync_world::{despawn_temporary_entities, entity_sync_system, SyncWorldPlugin};
use bevy_app::{App, Plugin};
use bevy_derive::{Deref, DerefMut};
use bevy_ecs::{
    resource::Resource,
    schedule::{
        InternedScheduleLabel, InternedSystemSet, IntoScheduleConfigs, Schedule,
        ScheduleBuildSettings, ScheduleLabel, Schedules,
    },
    world::{FromWorld, Mut, World},
};
use bevy_utils::default;

pub trait ExtractTarget: Resource + DerefMut<Target = App> {
    /// Creates an instance of this target from the [`App`] it should hold.
    fn create_from_app(app: App) -> Self;
}

/// Plugin that sets up the sub app for the [`AppLabel`] and handles extracting data from the
/// main world to the sub world.
pub struct ExtractPlugin<E: ExtractTarget> {
    marker: PhantomData<E>,

    pub base_schedule: fn() -> Schedule,
    pub schedule_label: InternedScheduleLabel,

    pub extract_set: InternedSystemSet,
    pub despawn_set: InternedSystemSet,
}

impl<E: ExtractTarget> ExtractPlugin<E> {
    pub fn new(
        base_schedule: fn() -> Schedule,
        schedule_label: InternedScheduleLabel,
        extract_set: InternedSystemSet,
        despawn_set: InternedSystemSet,
    ) -> Self {
        Self {
            marker: PhantomData,
            base_schedule,
            schedule_label,
            extract_set,
            despawn_set,
        }
    }
}

impl<E: ExtractTarget> Plugin for ExtractPlugin<E> {
    fn build(&self, app: &mut App) {
        app.add_plugins(SyncWorldPlugin::<E>::default());
        app.init_resource::<ScratchMainWorld>();

        let mut sub_app = App::new();

        let mut extract_schedule = Schedule::new(ExtractSchedule);
        // We skip applying any commands during the ExtractSchedule
        // so commands can be applied on the sub app’s thread.
        extract_schedule.set_build_settings(ScheduleBuildSettings {
            auto_insert_apply_deferred: false,
            ..default()
        });
        extract_schedule.set_apply_final_deferred(false);

        sub_app
            .add_schedule((self.base_schedule)())
            .add_schedule(extract_schedule)
            .allow_ambiguous_resource::<MainWorld>()
            .add_systems(
                self.schedule_label,
                (
                    // This set applies the commands from the extract schedule while the sub schedule
                    // is running in parallel with the main app.
                    apply_extract_commands.in_set(self.extract_set),
                    despawn_temporary_entities::<E>.in_set(self.despawn_set),
                ),
            );

        app.insert_resource(E::create_from_app(sub_app));
    }
}

/// Schedule in which data from the main world is 'extracted' into the sub world.
///
/// This step should be kept as short as possible to increase the "pipelining potential" for
/// running the next frame while processing the current frame.
///
/// This schedule is run on the sub world, but it also has access to the main world.
/// See [`MainWorld`] and [`Extract`](crate::Extract) for details on how to access main world data from this schedule.
#[derive(ScheduleLabel, PartialEq, Eq, Debug, Clone, Hash, Default)]
pub struct ExtractSchedule;

/// Applies the commands from the extract schedule. This happens during
/// the sub schedule rather than during extraction to allow the commands to run in parallel with the
/// main app when pipelined processing is enabled.
fn apply_extract_commands(sub_world: &mut World) {
    sub_world.resource_scope(|sub_world, mut schedules: Mut<Schedules>| {
        schedules
            .get_mut(ExtractSchedule)
            .unwrap()
            .apply_deferred(sub_world);
    });
}
/// The simulation [`World`] of the application, stored as a resource.
///
/// This resource is only available during [`ExtractSchedule`] and not
/// during command application of that schedule.
/// See [`Extract`](crate::Extract) for more details.
#[derive(Resource, Default, Deref, DerefMut)]
pub struct MainWorld(World);

/// A "scratch" world used to avoid allocating new worlds every frame when
/// swapping out the [`MainWorld`] for [`ExtractSchedule`].
#[derive(Resource, Default)]
struct ScratchMainWorld(World);

/// Syncs the entities for the given [`ExtractTarget`] between the main world and the sub world,
/// then performs extraction on all relevant entities.
pub fn sync_and_extract<E: ExtractTarget>(main_world: &mut World, sub_world: &mut World) {
    {
        #[cfg(feature = "trace")]
        let _stage_span = bevy_log::info_span!("entity_sync").entered();
        entity_sync_system::<E>(main_world, sub_world);
    }

    extract(main_world, sub_world);
}

/// Executes the [`ExtractSchedule`] step of the processor.
/// This updates the sub world with the extracted ECS data of the current frame.
pub fn extract(main_world: &mut World, sub_world: &mut World) {
    // temporarily add the app world to the sub world as a resource
    let scratch_world = main_world.remove_resource::<ScratchMainWorld>().unwrap();
    let inserted_world = core::mem::replace(main_world, scratch_world.0);
    sub_world.insert_resource(MainWorld(inserted_world));
    sub_world.run_schedule(ExtractSchedule);

    // move the app world back, as if nothing happened.
    let inserted_world = sub_world.remove_resource::<MainWorld>().unwrap();
    let scratch_world = core::mem::replace(main_world, inserted_world.0);
    main_world.insert_resource(ScratchMainWorld(scratch_world));
}

#[cfg(test)]
mod test {
    use bevy_app::{App, AppLabel, Startup};
    use bevy_derive::{Deref, DerefMut};
    use bevy_ecs::{prelude::*, schedule::ScheduleLabel};

    use crate::{
        extract_component::{ExtractComponent, ExtractComponentPlugin},
        extract_plugin::ExtractPlugin,
        sync_component::SyncComponent,
        sync_world::MainEntity,
    };

    #[derive(Debug, Hash, PartialEq, Eq, Clone, SystemSet)]
    pub enum MyScheduleSystems {
        ExtractCommands,
        PostCleanup,
    }

    #[derive(Resource, Deref, DerefMut)]
    pub struct ExtractApp(App);

    #[derive(ScheduleLabel, Debug, Hash, PartialEq, Eq, Clone, Default)]
    pub struct MySchedule;

    impl MySchedule {
        /// Sets up the base structure of the processing [`Schedule`].
        ///
        /// The sets defined in this enum are configured to run in order.
        pub fn base_schedule() -> Schedule {
            use MyScheduleSystems::*;

            let mut schedule = Schedule::new(Self);

            schedule.configure_sets((ExtractCommands, PostCleanup).chain());

            schedule
        }
    }

    #[derive(Component, Clone, Debug)]
    struct RenderComponent;

    #[derive(Component, Clone, Debug)]
    struct RenderComponentExtra;

    #[derive(Component, Clone, Debug, ExtractComponent)]
    #[extract_app(ExtractApp)]
    struct RenderComponentSeparate;

    #[derive(Component, Clone, Debug)]
    struct RenderComponentNoExtract;

    impl SyncComponent<ExtractApp> for RenderComponent {
        type Target = (RenderComponent, RenderComponentExtra);
    }

    impl ExtractComponent<ExtractApp> for RenderComponent {
        type QueryData = &'static Self;
        type QueryFilter = ();
        type Out = (RenderComponent, RenderComponentExtra);

        fn extract_component(
            _item: bevy_ecs::query::QueryItem<'_, '_, Self::QueryData>,
        ) -> Option<Self::Out> {
            Some((RenderComponent, RenderComponentExtra))
        }
    }

    #[test]
    fn extraction_works() {
        let mut app = App::new();

        app.add_plugins(ExtractPlugin::<ExtractApp>::new(
            |_, _| {},
            MySchedule::base_schedule,
            MySchedule.intern(),
            MyScheduleSystems::ExtractCommands.intern(),
            MyScheduleSystems::PostCleanup.intern(),
        ));
        app.add_plugins(ExtractComponentPlugin::<RenderComponent, ExtractApp>::default());
        app.add_plugins(ExtractComponentPlugin::<RenderComponentSeparate, ExtractApp>::default());
        app.add_systems(Startup, |mut commands: Commands| {
            commands.spawn((RenderComponent, RenderComponentSeparate));
        });

        let sub_app = app.get_sub_app_mut(ExtractApp).unwrap();

        // Normally RenderPlugin sets the RenderRecovery schedule as update, but for
        // testing we just use the Render schedule directly.
        sub_app.update_schedule = Some(MySchedule.intern());

        sub_app.world_mut().add_observer(
            |event: On<Add<(RenderComponent, RenderComponentExtra)>>, mut commands: Commands| {
                // Simulate data that's not extracted
                commands
                    .entity(event.entity)
                    .insert(RenderComponentNoExtract);
            },
        );

        app.update();

        // Check that all components have been extracted
        {
            let sub_app = app.get_sub_app_mut(ExtractApp).unwrap();
            sub_app
                .world_mut()
                .run_system_cached(
                    |entity: Single<(
                        &MainEntity,
                        Option<&RenderComponent>,
                        Option<&RenderComponentExtra>,
                        Option<&RenderComponentSeparate>,
                        Option<&RenderComponentNoExtract>,
                    )>| {
                        assert!(entity.1.is_some());
                        assert!(entity.2.is_some());
                        assert!(entity.3.is_some());
                        assert!(entity.4.is_some());
                    },
                )
                .unwrap();
        }

        // Remove RenderComponent
        app.world_mut()
            .run_system_cached(
                |mut commands: Commands, query: Query<Entity, With<RenderComponent>>| {
                    for entity in query {
                        commands.entity(entity).remove::<RenderComponent>();
                    }
                },
            )
            .unwrap();

        app.update();

        // Check that the extracted components have been removed
        {
            let sub_app = app.get_sub_app_mut(ExtractApp).unwrap();
            sub_app
                .world_mut()
                .run_system_cached(
                    |entity: Single<(
                        &MainEntity,
                        Option<&RenderComponent>,
                        Option<&RenderComponentExtra>,
                        Option<&RenderComponentSeparate>,
                        Option<&RenderComponentNoExtract>,
                    )>| {
                        assert!(entity.1.is_none());
                        assert!(entity.2.is_none());
                        assert!(entity.3.is_some());
                        assert!(entity.4.is_some());
                    },
                )
                .unwrap();
        }
    }

    #[derive(AppLabel, Debug, Hash, PartialEq, Eq, Clone, Default, Copy)]
    pub struct ExtractAppA;

    #[derive(AppLabel, Debug, Hash, PartialEq, Eq, Clone, Default, Copy)]
    pub struct ExtractAppB;

    #[derive(Component, Clone, Debug)]
    struct RenderComponentSeparateA;

    #[derive(Component, Clone, Debug)]
    struct RenderComponentSeparateB;

    #[derive(Component, Clone, Debug)]
    struct RenderComponentSeparateBoth;

    #[derive(Component, Clone, Debug, ExtractComponent)]
    #[extract_app(ExtractAppA, ExtractAppB)]
    struct RenderComponentDual;

    impl SyncComponent<ExtractAppA> for RenderComponentSeparateA {
        type Target = RenderComponentSeparateA;
    }

    impl ExtractComponent<ExtractAppA> for RenderComponentSeparateA {
        type QueryData = &'static Self;
        type QueryFilter = ();
        type Out = Self;

        fn extract_component(
            _item: bevy_ecs::query::QueryItem<'_, '_, Self::QueryData>,
        ) -> Option<Self::Out> {
            Some(RenderComponentSeparateA)
        }
    }

    impl SyncComponent<ExtractAppB> for RenderComponentSeparateB {
        type Target = RenderComponentSeparateB;
    }

    impl ExtractComponent<ExtractAppB> for RenderComponentSeparateB {
        type QueryData = &'static Self;
        type QueryFilter = ();
        type Out = Self;

        fn extract_component(
            _item: bevy_ecs::query::QueryItem<'_, '_, Self::QueryData>,
        ) -> Option<Self::Out> {
            Some(RenderComponentSeparateB)
        }
    }

    impl SyncComponent<ExtractAppA> for RenderComponentSeparateBoth {
        type Target = RenderComponentSeparateBoth;
    }

    impl ExtractComponent<ExtractAppA> for RenderComponentSeparateBoth {
        type QueryData = &'static Self;
        type QueryFilter = ();
        type Out = Self;

        fn extract_component(
            _item: bevy_ecs::query::QueryItem<'_, '_, Self::QueryData>,
        ) -> Option<Self::Out> {
            Some(RenderComponentSeparateBoth)
        }
    }

    impl SyncComponent<ExtractAppB> for RenderComponentSeparateBoth {
        type Target = RenderComponentSeparateBoth;
    }

    impl ExtractComponent<ExtractAppB> for RenderComponentSeparateBoth {
        type QueryData = &'static Self;
        type QueryFilter = ();
        type Out = Self;

        fn extract_component(
            _item: bevy_ecs::query::QueryItem<'_, '_, Self::QueryData>,
        ) -> Option<Self::Out> {
            Some(RenderComponentSeparateBoth)
        }
    }

    #[test]
    fn dual_extraction_works() {
        let mut app = App::new();

        app.add_plugins(ExtractPlugin::<ExtractAppA>::new(
            |_, _| {},
            MySchedule::base_schedule,
            MySchedule.intern(),
            MyScheduleSystems::ExtractCommands.intern(),
            MyScheduleSystems::PostCleanup.intern(),
        ));
        app.add_plugins(ExtractPlugin::<ExtractAppB>::new(
            |_, _| {},
            MySchedule::base_schedule,
            MySchedule.intern(),
            MyScheduleSystems::ExtractCommands.intern(),
            MyScheduleSystems::PostCleanup.intern(),
        ));

        app.add_plugins(ExtractComponentPlugin::<
            RenderComponentSeparateA,
            ExtractAppA,
        >::default());
        app.add_plugins(ExtractComponentPlugin::<
            RenderComponentSeparateB,
            ExtractAppB,
        >::default());
        app.add_plugins(ExtractComponentPlugin::<
            RenderComponentSeparateBoth,
            ExtractAppA,
        >::default());
        app.add_plugins(ExtractComponentPlugin::<
            RenderComponentSeparateBoth,
            ExtractAppB,
        >::default());
        app.add_plugins(ExtractComponentPlugin::<RenderComponentDual, ExtractAppA>::default());
        app.add_plugins(ExtractComponentPlugin::<RenderComponentDual, ExtractAppB>::default());

        app.add_systems(Startup, |mut commands: Commands| {
            commands.spawn((
                RenderComponentSeparateA,
                RenderComponentSeparateB,
                RenderComponentSeparateBoth,
                RenderComponentDual,
            ));
        });

        let sub_app_a = app.get_sub_app_mut(ExtractAppA).unwrap();
        sub_app_a.update_schedule = Some(MySchedule.intern());

        let sub_app_b = app.get_sub_app_mut(ExtractAppB).unwrap();
        sub_app_b.update_schedule = Some(MySchedule.intern());

        app.update();

        // Check that all components have been extracted
        {
            let sub_app_a = app.get_sub_app_mut(ExtractAppA).unwrap();
            sub_app_a
                .world_mut()
                .run_system_cached(
                    |entity: Single<(
                        &MainEntity,
                        Option<&RenderComponentSeparateA>,
                        Option<&RenderComponentSeparateB>,
                        Option<&RenderComponentSeparateBoth>,
                        Option<&RenderComponentDual>,
                    )>| {
                        assert!(entity.1.is_some());
                        assert!(entity.2.is_none());
                        assert!(entity.3.is_some());
                        assert!(entity.4.is_some());
                    },
                )
                .unwrap();
        }

        {
            let sub_app_b = app.get_sub_app_mut(ExtractAppB).unwrap();
            sub_app_b
                .world_mut()
                .run_system_cached(
                    |entity: Single<(
                        &MainEntity,
                        Option<&RenderComponentSeparateA>,
                        Option<&RenderComponentSeparateB>,
                        Option<&RenderComponentSeparateBoth>,
                        Option<&RenderComponentDual>,
                    )>| {
                        assert!(entity.1.is_none());
                        assert!(entity.2.is_some());
                        assert!(entity.3.is_some());
                        assert!(entity.4.is_some());
                    },
                )
                .unwrap();
        }

        // Remove RenderComponentSeparateA
        app.world_mut()
            .run_system_cached(
                |mut commands: Commands, query: Query<Entity, With<RenderComponentSeparateA>>| {
                    for entity in query {
                        commands.entity(entity).remove::<RenderComponentSeparateA>();
                    }
                },
            )
            .unwrap();

        app.update();

        // Check that the extracted components have been removed
        {
            let sub_app_a = app.get_sub_app_mut(ExtractAppA).unwrap();
            sub_app_a
                .world_mut()
                .run_system_cached(
                    |entity: Single<(
                        &MainEntity,
                        Option<&RenderComponentSeparateA>,
                        Option<&RenderComponentSeparateB>,
                        Option<&RenderComponentSeparateBoth>,
                        Option<&RenderComponentDual>,
                    )>| {
                        assert!(entity.1.is_none());
                        assert!(entity.2.is_none());
                        assert!(entity.3.is_some());
                        assert!(entity.4.is_some());
                    },
                )
                .unwrap();
        }

        {
            let sub_app_b = app.get_sub_app_mut(ExtractAppB).unwrap();
            sub_app_b
                .world_mut()
                .run_system_cached(
                    |entity: Single<(
                        &MainEntity,
                        Option<&RenderComponentSeparateA>,
                        Option<&RenderComponentSeparateB>,
                        Option<&RenderComponentSeparateBoth>,
                        Option<&RenderComponentDual>,
                    )>| {
                        assert!(entity.1.is_none());
                        assert!(entity.2.is_some());
                        assert!(entity.3.is_some());
                        assert!(entity.4.is_some());
                    },
                )
                .unwrap();
        }
    }
}
