//! Terrain-блоки: сборка мешей 64×64 тайлов, LOD, dirty-перестройки и атлас.
//!
//! Видимые блоки рисуются одним мешем на блок: все тайлы блока — квады в
//! общей текстуре-атласе. При отдалении камеры соседние тайлы агрегируются
//! в ячейки (LOD), и в ячейке берётся доминирующий тип тайла. Смена LOD
//! атомарна: сцена нового уровня строится на фоне старой, и старая остаётся
//! на экране, пока новая не покроет весь вид — иначе по краям экрана мигали
//! бы чёрные куски недостроенных блоков. Спрайты объектов/предметов блока
//! спавнит `sprites.rs`; здесь блоки только собираются и перестраиваются.

// Bevy-коллекции: hashbrown с детерминированным foldhash вместо SipHash.
// Ключи - пары `i32` (BlockPos/ChunkPos), приходящие из симуляции, поэтому защита от 
// HashDoS не нужна, а хэширование на этих картах идёт в hotpath рендера каждый кадр.
use bevy::platform::collections::{HashMap, HashSet};
use std::sync::Arc;

use bevy::asset::RenderAssetUsages;
use bevy::camera::primitives::Aabb;
use bevy::camera::visibility::NoAutoAabb;
use bevy::ecs::system::SystemParam;
use bevy::mesh::{Indices, PrimitiveTopology, VertexAttributeValues};
use bevy::pbr::{ExtendedMaterial, MaterialExtension};
use bevy::prelude::*;
use bevy::reflect::TypePath;
use bevy::render::render_resource::AsBindGroup;
use bevy::shader::ShaderRef;

use crate::app::camera::WorldCamera;
use crate::app::state::{ClockRes, GameState};
use crate::simulation::dirty::DirtyTiles;
use crate::simulation::{ChunkPos, Heightmap, TerrainTiles, TilePos, TileType, World, CHUNK_SIZE, TILE_SIZE};
use crate::ui::UiFont;

use super::isometric::{MAX_WORLD_HEIGHT, WORLD_TILE_SIZE, height_to_world};
use super::sprites::spawn_block_decor;
use super::textures::TextureAtlases;

/// Размер блока на LOD 0 — по чанкам (16×16): правка одного тайла
/// пересобирает маленький меш, а не блок 64×64.
pub(crate) const LOD0_BLOCK_TILES: i32 = 16;

/// Стенки ниже этой высоты (в мировых единицах) заливаются основным цветом
/// тайла вместо растянутой текстуры. 0.1 тайла = 1.6 юнита.
const FLAT_WALL_MAX_WORLD: f32 = TILE_SIZE * 0.1;

/// Сторона terrain-меша для данного LOD: 16 (LOD 0), 32 (LOD 1), дальше
/// `16 · 2^LOD` — блок всегда несёт максимум 16×16 ячеек. Так число блоков,
/// мешей и draw call на экране не растёт с отдалением: на одном экране
/// всегда ~одинаковое число ячеек, просто крупнее. Без этого на LOD 4
/// (ячейка 16 тайлов, блок 64) видимая область большой карты требовала
/// больше десяти тысяч отдельных мешей-сущностей.
pub(crate) fn block_tiles_for_lod(lod: u32) -> i32 {
    // LOD 0 — 16 тайлов, LOD 1 — 32; это ровно `16 << lod`, поэтому
    // отдельные ветки не нужны.
    LOD0_BLOCK_TILES << lod.min(MAX_LOD)
}

/// Параметры разрежения dirty-перестроек на крупных LOD: пауза между
/// окнами и порция тайлов за окно. Оба значения индексируются одинаково
/// (LOD − 3).
#[derive(Clone, Copy)]
struct DirtyFlushRate {
    /// Пауза между пересборками, секунд.
    interval_secs: f32,
    /// Сколько dirty-тайлов обработать за одно окно.
    tiles: usize,
}

/// На LOD ≤ 2 правки видны сразу; дальше частые пересборки больших мешей на
/// огромном мире давали рывки — обновления разрежаются.
const DIRTY_FLUSH_RATES: [DirtyFlushRate; 4] = [
    DirtyFlushRate {
        interval_secs: 0.1,
        tiles: 64,
    },
    DirtyFlushRate {
        interval_secs: 0.2,
        tiles: 32,
    },
    DirtyFlushRate {
        interval_secs: 0.4,
        tiles: 2,
    },
    DirtyFlushRate {
        interval_secs: 0.8,
        tiles: 1,
    },
];

/// Предел очереди dirty-рельефа на дальних LOD. Массовые правки (эрозия,
/// рост травы на огромном мире на x100) могут порождать тысячи тайлов за
/// кадр; далёкий меш всё равно не показывает разницу в один тайл, поэтому
/// backlog сверх предела сбрасывается, а не копится в ОЗУ. При смене LOD
/// сцена соберётся заново из актуального мира.
const MAX_PENDING_DIRTY_TERRAIN: usize = 4096;

/// Желаемый размер агрегированной ячейки на экране, в пикселях.
/// Менялось вручную при тюнинге — тест LOD-порогов берёт значение отсюда.
pub(crate) const TARGET_CELL_PX: f32 = 2.0;

/// Максимальный уровень детализации (ячейка 2^MAX_LOD тайлов).
pub(crate) const MAX_LOD: u32 = 6;



/// Верхняя граница бюджета построения блоков за кадр.
const BUILD_BLOCKS_MAX: usize = 32;

/// Максимальный LOD, на котором рисуются объекты и предметы блока.
///
/// Декор рисуется только вплотную к камере. На LOD 1 ячейка уже 2×2 тайла,
/// а видимая область большой карты (2048²) покрывает ~1800×1000 тайлов:
/// пер-тайловые спрайты давали десятки тысяч Bevy-сущностей и роняли FPS
/// даже при том, что сами предметы — точки в несколько пикселей. Дальше
/// LOD 0 декор не создаётся вовсе; вид на дальних планах задаёт рельеф.
const DECOR_MAX_LOD: u32 = 0;

/// Рисуется ли декор (объекты, культуры, предметы) на этом LOD.
pub(crate) fn decor_visible_at(lod: u32) -> bool {
    lod == DECOR_MAX_LOD
}

/// Запас вокруг видимой области, в тайлах (деревья выступают за свой тайл).
const VIEW_MARGIN_TILES: f32 = 10.0;

const TERRAIN_LENS_SHADER_PATH: &str = "shaders/terrain_lens.wesl";
const TERRAIN_SHADE_SHADER_PATH: &str = "shaders/terrain_shade.wesl";

#[derive(Asset, TypePath, AsBindGroup, Debug, Clone)]
pub(crate) struct TerrainLensExtension {}

impl MaterialExtension for TerrainLensExtension {
    fn fragment_shader() -> ShaderRef {
        TERRAIN_LENS_SHADER_PATH.into()
    }

    fn enable_prepass() -> bool {
        false
    }
}

pub(crate) type TerrainMaterial = ExtendedMaterial<StandardMaterial, TerrainLensExtension>;

/// Обычный материал террейна: тот же StandardMaterial, но с фрагментным
/// затенением по наклону поверхности. Без vertex color — 16 байт/вершину
/// не тратятся, когда линзы выключены.
#[derive(Asset, TypePath, AsBindGroup, Debug, Clone)]
pub(crate) struct TerrainShadeExtension {}

impl MaterialExtension for TerrainShadeExtension {
    fn fragment_shader() -> ShaderRef {
        TERRAIN_SHADE_SHADER_PATH.into()
    }

    fn enable_prepass() -> bool {
        false
    }
}

pub(crate) type TerrainShadeMaterial = ExtendedMaterial<StandardMaterial, TerrainShadeExtension>;

/// Ассеты рендера террейна одним параметром: у `render_world` уже 16
/// аргументов, а Bevy реализует `System` только до 16 включительно.
#[derive(SystemParam)]
pub(crate) struct TerrainAssets<'w> {
    pub(crate) meshes: ResMut<'w, Assets<Mesh>>,
    pub(crate) materials: ResMut<'w, Assets<StandardMaterial>>,
    pub(crate) terrain_materials: Res<'w, Assets<TerrainMaterial>>,
    pub(crate) shade_materials: Res<'w, Assets<TerrainShadeMaterial>>,
}

/// Материал terrain-блока: с линзами (расширенный шейдер + vertex color)
/// или обычный затенённый без цвета.
#[derive(Clone)]
pub(crate) enum TerrainMaterialHandle {
    Lens(Handle<TerrainMaterial>),
    Shade(Handle<TerrainShadeMaterial>),
}

/// Построенный terrain-блок: сущность и её меш (если в блоке есть тайлы).
pub(crate) struct BuiltBlock {
    pub(crate) entity: Entity,
    /// Собственный меш блока. У fallback-заглушки — `None`: её меш общий
    /// (см. `FallbackQuads`) и не должен удаляться вместе с блоком.
    pub(crate) mesh: Option<Handle<Mesh>>,
    /// Меши декора блока (объекты/предметы, один на атлас). Их нужно
    /// освобождать вручную: Assets<Mesh> не удаляет ассет по дропу Handle.
    pub(crate) decor_meshes: Vec<Handle<Mesh>>,
    pub(crate) lod: u32,
    pub(crate) fallback: bool,
}

/// Общие меши placeholder-блоков: `[без цвета, с цветом]` × индекс атласа.
/// Квад единичный (0..1 в плоскости XY), поэтому один меш обслуживает все
/// заглушки одного вида тайла; размер и высота приходят из `Transform`.
#[derive(Default)]
struct FallbackQuads {
    quads: [Vec<Option<Handle<Mesh>>>; 2],
}

impl FallbackQuads {
    /// Меш для вида тайла; создаётся при первом обращении. `with_color`
    /// меняет только наличие vertex color: без линз атрибут не нужен.
    fn handle(
        &mut self,
        meshes: &mut Assets<Mesh>,
        index: u8,
        with_color: bool,
        tile_uv: &[[f32; 4]],
    ) -> Handle<Mesh> {
        let quads = &mut self.quads[usize::from(with_color)];
        let index = index as usize;
        if quads.len() <= index {
            quads.resize(index + 1, None);
        }
        quads[index]
            .get_or_insert_with(|| meshes.add(fallback_quad_mesh(index as u8, with_color, tile_uv)))
            .clone()
    }
}

/// Координаты terrain-блока в сетке блоков.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct BlockPos {
    pub x: i32,
    pub y: i32,
}

/// Состояние рендера мира: материал, активные блоки и переход LOD.
#[derive(Resource, Default)]
pub(crate) struct TerrainRender {
    pub(crate) material: Option<Handle<TerrainMaterial>>,
    /// Обычный материал без vertex color (линзы выключены), с затенением.
    pub(crate) shade_material: Option<Handle<TerrainShadeMaterial>>,
    /// Текущий режим мешей: `true` — с vertex color и lens-материалом.
    pub(crate) lens_mode: Option<bool>,
    /// Готовая сцена текущего LOD: видимые блоки.
    pub(crate) active: HashMap<BlockPos, BuiltBlock>,
    /// Строящаяся сцена нового LOD; активная остаётся на экране до её готовности.
    pub(crate) incoming: Option<IncomingLod>,
    pub(crate) lod: u32,
    /// Последний желаемый (по масштабу) LOD и сколько он держится: переход
    /// запускается только после `LOD_SETTLE_SECS`, чтобы зум колесом не
    /// перезапускал сборку сцены каждый кадр.
    pub(crate) desired_lod: u32,
    pub(crate) desired_lod_secs: f32,
    /// Множитель цвета terrain-тайлов по чанкам, задаваемый линзами.
    pub(crate) lens_tints: Arc<HashMap<ChunkPos, [f32; 4]>>,
    /// Общие меши placeholder-блоков (один единичный квад на вид тайла).
    fallback_quads: FallbackQuads,
    /// Очередь dirty-рельефа между обновлениями на крупных LOD: на LOD > 2
    /// пересборки больших мешей разрежаются, остаток ждёт следующего окна.
    /// Тайл остаётся здесь до фактической пересборки — потерять правку
    /// при отмене LOD-перехода или смене зума нельзя.
    pending_terrain: DirtyTiles,
    /// Накопленное время с последнего обновления dirty на крупном LOD.
    dirty_flush_secs: f32,
}

/// Сцена нового LOD, достраивающаяся на фоне активной.
pub(crate) struct IncomingLod {
    pub(crate) lod: u32,
    pub(crate) blocks: HashMap<BlockPos, BuiltBlock>,
}

/// Счётчики рендера для FPS-панели:
/// события dirty по каналам, перестройки блоков, время сборки мешей,
/// число видимых блоков и спрайтов. События и время накапливаются с
/// прошлого опроса панели; панель сбрасывает их, читая. Только для
/// отладки, на симуляцию не влияет.
#[derive(Resource, Default)]
pub(crate) struct RenderMetrics {
    /// Terrain-события dirty с прошлого опроса панели.
    pub(crate) terrain_events: u32,
    /// Decor-события dirty (объекты/предметы) с прошлого опроса панели.
    pub(crate) decor_events: u32,
    /// Полных перестроек terrain-блоков с прошлого опроса панели.
    pub(crate) rebuilds: u32,
    /// Суммарное время `build_block_mesh` с прошлого опроса панели, мс.
    pub(crate) mesh_build_ms: f32,
    /// Видимых terrain-блоков на текущий кадр.
    pub(crate) visible_blocks: u32,
    /// Спрайтов-детей terrain-блоков на текущий кадр (объекты, предметы,
    /// счётчики).
    pub(crate) block_sprites: u32,
    /// Включён ли расширенный режим F3. Панель выставляет флаг; вне F3
    /// дорогие счётчики (обход детей блоков) не считаются.
    pub(crate) extended: bool,
    /// Остаток до следующего пересчёта `block_sprites`, секунд.
    pub(crate) sprites_refresh_secs: f32,
}

/// Ключ видимой области: пока камера/окно не изменились, список видимых
/// блоков не пересобирается (сортировка и HashSet на 1000+ блоков — не
/// бесплатные). `step` входит в ключ: сетка видимых блоков зависит от LOD.
#[derive(Clone, Copy, PartialEq)]
struct VisibleKey {
    translation: Vec3,
    rotation: Quat,
    scale: f32,
    viewport: Vec2,
    world_tiles: i32,
    step: i32,
}

/// Кэш видимой области между кадрами.
#[derive(Default)]
pub(crate) struct VisibleCache {
    key: Option<VisibleKey>,
    blocks: Vec<BlockPos>,
    set: HashSet<BlockPos>,
}

/// Пауза стабилизации зума перед запуском перехода LOD: пока колесо
/// крутится, не начинаем новую сцену каждые несколько кадров.
const LOD_SETTLE_SECS: f32 = 0.12;

/// Метка сущности terrain-блока.
#[derive(Component)]
pub(crate) struct TerrainBlock;

pub(crate) fn ensure_ground_material(
    mut render: ResMut<TerrainRender>,
    atlases: Option<Res<TextureAtlases>>,
    mut materials: ResMut<Assets<TerrainMaterial>>,
    mut shade_materials: ResMut<Assets<TerrainShadeMaterial>>,
) {
    let Some(atlases) = atlases else {
        return;
    };
    if render.material.is_none() {
        render.material = Some(materials.add(ExtendedMaterial {
            base: StandardMaterial {
                base_color_texture: Some(atlases.tiles.image.clone()),
                alpha_mode: AlphaMode::Opaque,
                unlit: true,
                ..default()
            },
            extension: TerrainLensExtension {},
        }));
    }
    if render.shade_material.is_none() {
        render.shade_material = Some(shade_materials.add(ExtendedMaterial {
            base: StandardMaterial {
                base_color_texture: Some(atlases.tiles.image.clone()),
                alpha_mode: AlphaMode::Opaque,
                unlit: true,
                ..default()
            },
            extension: TerrainShadeExtension {},
        }));
    }
}

/// Перерисовывает видимые блоки мира и их деревья.
pub(crate) fn render_world(
    mut commands: Commands,
    time: Res<Time>,
    clock: Res<ClockRes>,
    mut state: ResMut<GameState>,
    mut render: ResMut<TerrainRender>,
    mut metrics: ResMut<RenderMetrics>,
    assets: TerrainAssets,
    mut sprite_assets: ResMut<super::sprites::WorldSpriteAssets>,
    atlases: Option<Res<TextureAtlases>>,
    font: Res<UiFont>,
    camera: Query<(&Camera, &Transform, &Projection), With<WorldCamera>>,
    terrain_blocks: Query<&Children, With<TerrainBlock>>,
    mut mesh_scratch: Local<BlockMeshScratch>,
    mut mesh_pool: Local<MeshBufferPool>,
    mut visible_caches: Local<VisibleCaches>,
    mut dirty_batch: Local<Vec<TilePos>>,
) {
    let TerrainAssets {
        mut meshes,
        mut materials,
        terrain_materials,
        shade_materials,
    } = assets;
    // Мир перегенерирован: убираем обе сцены и начинаем с нуля. Очередь
    // dirty-рельефа старого мира тоже не нужна.
    if state.pending_rerender {
        state.pending_rerender = false;
        state.dirty_tiles.clear();
        clear_all_blocks(&mut commands, &mut meshes, &mut render, &mut mesh_pool);
        render.lod = 0;
        render.desired_lod = 0;
        render.desired_lod_secs = 0.0;
        render.pending_terrain.clear();
        render.dirty_flush_secs = 0.0;
    }

    // Прямое заимствование полей `GameState`: ниже одновременно живут
    // `world` (из `state.world`) и запись `state.dirty_tiles`, а через
    // `ResMut` заимствователь не всегда видит, что поля не пересекаются.
    let state = &mut *state;

    let Some(world) = state.world.as_ref() else {
        // Мир выгружен (идёт генерация нового): сцену тоже освобождаем,
        // иначе её меши и сущности висят в памяти всё время загрузки.
        // Во время фонового сохранения мир временно в потоке — сцена
        // остаётся замороженным кадром (см. `saves`).
        if !state.saving {
            clear_all_blocks(&mut commands, &mut meshes, &mut render, &mut mesh_pool);
        }
        return;
    };
    let lenses_enabled = state.lenses.sentients || state.lenses.buildings;
    // Материал и наличие vertex color зависят от линз: без линз меш не
    // несёт атрибут цвета (16 байт/вершину и аллокацию на блок).
    let material = if lenses_enabled {
        let Some(handle) = render.material.clone() else {
            return;
        };
        if terrain_materials.get(&handle).is_none() {
            return;
        }
        TerrainMaterialHandle::Lens(handle)
    } else {
        let Some(handle) = render.shade_material.clone() else {
            return;
        };
        if shade_materials.get(&handle).is_none() {
            return;
        }
        TerrainMaterialHandle::Shade(handle)
    };
    if render.lens_mode != Some(lenses_enabled) {
        render.lens_mode = Some(lenses_enabled);
        clear_all_blocks(&mut commands, &mut meshes, &mut render, &mut mesh_pool);
    }
    let with_color = lenses_enabled;
    let Some(atlases) = atlases else {
        return;
    };
    let Ok((camera, camera_transform, projection)) = camera.single() else {
        return;
    };
    let Projection::Orthographic(ortho) = projection else {
        return;
    };
    // Изменённые тайлы изымаются только после ранних выходов: если кадр
    // нельзя отрисовать (нет мира/материала/камеры), правки остаются в
    // состоянии и обработаются следующим кадром, а не потеряются.
    // Дальше списки «расходуются» рендером и возвращаются очищенными
    // (ёмкости множеств и векторов не теряются — иначе HashSet
    // аллоцировался бы заново каждый кадр).
    let mut dirty = std::mem::take(&mut state.dirty_tiles);
    metrics.terrain_events += dirty.terrain.len() as u32;
    metrics.decor_events += dirty.decor.len() as u32;
    // Тряска деревьев от удара топором: смещения живут в рендере, а
    // прогресс рубки — в симуляции. Кадр точечно пересобирает декор
    // тайлов, у которых смещение изменилось (и вернувшихся в ноль).
    if sprite_assets.update_tree_shakes(world, clock.0.tick, camera_transform.rotation) {
        metrics.decor_events += sprite_assets.shaken_tiles().len() as u32;
        for &pos in sprite_assets.shaken_tiles() {
            dirty.decor(pos);
        }
    }
    let lens_tints = Arc::clone(&render.lens_tints);

    // Dirty-рельеф копится в очереди и обрабатывается по бюджету. На LOD 0–2
    // правки видны сразу (меши маленькие или их немного). На дальних LOD
    // пересборка 64×64-меша дорогая и на большом мире случалась бы каждый
    // кадр — обновления разрежаются, остаток ждёт следующего окна.
    // Тайлы блоков, которых нет в сцене (за кадром/ещё не построены),
    // отбрасываются: такой блок при появлении соберётся из актуального мира.
    if !dirty.terrain.is_empty() {
        let active_step = block_tiles_for_lod(render.lod);
        let incoming_step = render
            .incoming
            .as_ref()
            .map(|incoming| block_tiles_for_lod(incoming.lod));
        for &tile in &dirty.terrain {
            let active_block = BlockPos {
                x: tile.x.div_euclid(active_step),
                y: tile.y.div_euclid(active_step),
            };
            let in_active = render.active.contains_key(&active_block);
            let in_incoming = incoming_step.is_some_and(|step| {
                let block = BlockPos {
                    x: tile.x.div_euclid(step),
                    y: tile.y.div_euclid(step),
                };
                render
                    .incoming
                    .as_ref()
                    .is_some_and(|incoming| incoming.blocks.contains_key(&block))
            });
            if !in_active && !in_incoming {
                continue;
            }
            if render.pending_terrain.terrain.len() >= MAX_PENDING_DIRTY_TERRAIN {
                render.pending_terrain.clear();
            }
            render.pending_terrain.terrain(tile);
        }
    }
    let active_lod = render.lod;
    dirty_batch.clear();
    if !render.pending_terrain.terrain.is_empty() {
        let flush = dirty_flush_rate(active_lod);
        let due = if active_lod <= 2 {
            true
        } else {
            render.dirty_flush_secs += time.delta_secs();
            render.dirty_flush_secs >= flush.interval_secs
        };
        if due {
            // На ближних LOD очередь обрабатывается целиком; старое
            // накопленное время не должно ускорять первое окно после
            // отдаления.
            render.dirty_flush_secs = 0.0;
            render
                .pending_terrain
                .take_terrain_batch_into(flush.tiles, &mut dirty_batch);
        }
    }
    // Точечная перестройка terrain-блоков (инструменты редактора, добыча
    // травы, растительность): блок пересобирается целиком, вместе с
    // дочерними объектами.
    if !dirty_batch.is_empty() {
        rebuild_dirty_blocks(
            &mut commands, &mut meshes, &mut materials, &mut sprite_assets, world,
            &material, with_color, camera_transform.rotation, &atlases, &font,
            dirty_batch.as_slice(), &mut render, &mut metrics, &lens_tints,
            &mut mesh_scratch, &mut mesh_pool,
        );
    }
    // Объекты и предметы (декор) не меняют геометрию меша: достаточно
    // пересобрать дочерние спрайты затронутых блоков.
    if !dirty.decor.is_empty() {
        refresh_decor(
            &mut commands, &mut meshes, &mut materials, &mut sprite_assets, world,
            camera_transform.rotation, &atlases, &font, &dirty.decor, &mut render, &mut mesh_scratch,
        );
    }
    if ortho.area.width() <= 0.0 || ortho.area.height() <= 0.0 {
        state.dirty_tiles = dirty;
        return;
    }
    let Some(viewport_size) = camera.logical_viewport_size() else {
        state.dirty_tiles = dirty;
        return;
    };
    // Проверяем проекцию 3D-границ каждого блока, а не пересечения лучей
    // только по углам viewport. Это остаётся консервативным для любого
    // промежуточного рельефа и не теряет блоки при панорамировании.
    let world_tiles = world.size.tiles() as i32;
    let half_view = viewport_size * (ortho.scale * 0.5);
    let margin = VIEW_MARGIN_TILES * WORLD_TILE_SIZE;

    let raw_lod = lod_for_scale(ortho.scale).min(if lenses_enabled { 4 } else { MAX_LOD });
    // Переход LOD стартует только после короткой паузы зума: иначе колесо
    // перезапускает `incoming` каждые несколько кадров и выбрасывает работу.
    if raw_lod == render.desired_lod {
        render.desired_lod_secs += time.delta_secs();
    } else {
        render.desired_lod = raw_lod;
        render.desired_lod_secs = 0.0;
    }
    let lod_settled = render.desired_lod_secs >= LOD_SETTLE_SECS;
    // Отдаление не ждёт паузы зума: новый LOD грубее (блоков в кадре в 4^ΔLOD
    // раз меньше), переключение дешёвое. С дебаунсом при быстром колесе
    // `desired_lod` сбрасывался каждый кадр, переключение не наступало вовсе,
    // и новая (выросшая) часть вида оставалась чёрной — выглядело как
    // мигание карты. Приближение по-прежнему дебаунсится: там сцена
    // строится второй, скрытой, и частые перезапуски выбрасывали бы работу.
    let lod = if lod_settled || raw_lod > render.lod {
        raw_lod
    } else {
        render.incoming.as_ref().map_or(render.lod, |inc| inc.lod)
    };

    // Управление переходом: активная сцена остаётся на экране, пока строится
    // новая. Исключение — отдаление (`lod > render.lod`): сцена нового уровня
    // грубее в 4^ΔLOD раз, и строить её отдельным слоем незачем. Старая
    // (слишком подробная) сцена на новом масштабе покрыла бы всю карту
    // блоками 16×16 — на 4096² это 65 536 сущностей и mesh-ассетов, огромный
    // пик ОЗУ и десятки секунд сборки (это и было «утечкой» при зуме).
    // Переключаемся сразу: активная сцена удаляется, а её новая видимая
    // область тут же закрывается placeholder-блоками и достраивается
    // бюджетом (см. ниже).
    match lod_transition_for(lod, render.lod, render.incoming.as_ref().map(|inc| inc.lod)) {
        LodTransition::None | LodTransition::Continue => {}
        LodTransition::Cancel => {
            drop_incoming(&mut commands, &mut meshes, &mut render, &mut mesh_pool)
        }
        LodTransition::Start if lod > render.lod => {
            drop_incoming(&mut commands, &mut meshes, &mut render, &mut mesh_pool);
            clear_all_blocks(&mut commands, &mut meshes, &mut render, &mut mesh_pool);
            render.lod = lod;
        }
        LodTransition::Start => {
            drop_incoming(&mut commands, &mut meshes, &mut render, &mut mesh_pool);
            render.incoming = Some(IncomingLod {
                lod, blocks: HashMap::new(),
            });
        }
    }

    // --- Активная сцена. Размер блока зависит от её LOD: 16 тайлов на LOD 0
    // (по чанкам), 32 на LOD 1, дальше 16·2^LOD — блок всегда 16×16 ячеек. ---
    let active_step = block_tiles_for_lod(render.lod);
    let active_blocks_per_side = blocks_per_side(world_tiles, active_step);
    let active_key = VisibleKey {
        translation: camera_transform.translation,
        rotation: camera_transform.rotation,
        scale: ortho.scale,
        viewport: viewport_size,
        world_tiles,
        step: active_step,
    };
    ensure_visible(
        &mut visible_caches.active,
        active_key,
        active_step,
        active_blocks_per_side,
        world_tiles,
        camera_transform,
        half_view,
        margin,
        ortho.near,
        ortho.far,
    );
    if visible_caches.active.blocks.is_empty() {
        clear_all_blocks(&mut commands, &mut meshes, &mut render, &mut mesh_pool);
        state.dirty_tiles = dirty;
        return;
    }

    // Новая часть viewport сразу получает дешёвый плоский placeholder,
    // вместо чёрного фона на время построения полноразмерного блока.
    // Заполнение не ограничено бюджетом: пустота на экране заметнее
    // десятка плоских квадов, а сами placeholder'ы стоят копейки.
    let fallback_lod = render.lod;
    for block in visible_caches.active.blocks.iter().copied() {
        if render.active.contains_key(&block) {
            continue;
        }
        let built = build_fallback_block(
            &mut commands,
            &mut render,
            &mut meshes,
            world,
            &material,
            block,
            fallback_lod,
            with_color,
            atlases.tile_uv(),
            &mut mesh_scratch.counts,
        );
        render.active.insert(block, built);
    }

    // Убираем блоки активной сцены, которые перестали быть видимыми.
    // Проверка работает и во время LOD-перехода: невидимые блоки не нужны
    // ни старой сцене (они за кадром), ни новой — а накопление таких блоков
    // с их пер-тайловым декором и было «утечкой» при быстром отдалении.
    // Список переиспользуется между кадрами (движение камеры — каждый кадр).
    {
        let mut stale = std::mem::take(&mut visible_caches.stale);
        stale.clear();
        stale.extend(
            render
                .active
                .keys()
                .copied()
                .filter(|pos| !visible_caches.active.set.contains(pos)),
        );
        for pos in stale.drain(..) {
            if let Some(block) = render.active.remove(&pos) {
                despawn_block(&mut commands, &mut meshes, &mut mesh_pool, block);
            }
        }
        visible_caches.stale = stale;
    }

    // Во время перехода активную сцену не наращиваем: она всё равно будет
    // заменена целиком, а бюджет нужен на новую. Достраивание работает,
    // только когда перехода нет. Пока зум не стабилизировался и желаемый
    // LOD отличается от активного, тоже не строим: иначе в паузе дебаунса
    // успели бы собраться блоки старого LOD с декором.
    let stale_lod = !lod_settled && raw_lod != render.lod;
    if render.incoming.is_none() && !stale_lod {
        let budget = build_budget(active_step);
        let mut built_now = 0_usize;
        for block in visible_caches.active.blocks.iter().copied() {
            if built_now >= budget {
                break;
            }
            let needs_rebuild = render
                .active
                .get(&block)
                .is_some_and(|built| built.fallback || built.lod != render.lod);
            if !needs_rebuild {
                continue;
            }
            if let Some(old) = render.active.remove(&block) {
                despawn_block(&mut commands, &mut meshes, &mut mesh_pool, old);
            }
            let built = build_block(
                &mut commands, &mut meshes, &mut materials, &mut sprite_assets, world,
                &material, with_color, camera_transform.rotation, &atlases, &font,
                &mut metrics, block, render.lod, Visibility::Visible, &lens_tints,
                &mut mesh_scratch, &mut mesh_pool,
            );
            render.active.insert(block, built);
            built_now += 1;
        }
    }

    // --- Сцена нового LOD: своя сетка блоков (сторона от LOD), своя
    // видимая область. Когда она покрывает весь вид — подменяем активную
    // одним кадром, чтобы на экране не было чёрных кусков. ---
    let mut swap_ready = false;
    if let Some(incoming_lod) = render.incoming.as_ref().map(|inc| inc.lod) {
        let incoming_step = block_tiles_for_lod(incoming_lod);
        let incoming_blocks_per_side = blocks_per_side(world_tiles, incoming_step);
        let incoming_key = VisibleKey {
            translation: camera_transform.translation,
            rotation: camera_transform.rotation,
            scale: ortho.scale,
            viewport: viewport_size,
            world_tiles,
            step: incoming_step,
        };
        ensure_visible(
            &mut visible_caches.incoming,
            incoming_key,
            incoming_step,
            incoming_blocks_per_side,
            world_tiles,
            camera_transform,
            half_view,
            margin,
            ortho.near,
            ortho.far,
        );
        let incoming = render.incoming.as_mut().unwrap();
        let mut blocks = std::mem::take(&mut incoming.blocks);
        let budget = build_budget(incoming_step);
        let mut missing = visible_caches
            .incoming
            .blocks
            .iter()
            .filter(|block| !blocks.contains_key(*block))
            .count();
        let mut built_now = 0_usize;
        for block in visible_caches.incoming.blocks.iter().copied() {
            if built_now >= budget {
                break;
            }
            if blocks.contains_key(&block) {
                continue;
            }
            let built = build_block(
                &mut commands, &mut meshes, &mut materials, &mut sprite_assets,
                world, &material, with_color,
                camera_transform.rotation, &atlases, &font, &mut metrics, block, incoming_lod,
                Visibility::Hidden, &lens_tints, &mut mesh_scratch, &mut mesh_pool,
            );
            blocks.insert(block, built);
            built_now += 1;
            missing -= 1;
        }
        swap_ready = missing == 0;
        render.incoming.as_mut().unwrap().blocks = blocks;
    }
    if swap_ready {
        promote_incoming(
            &mut commands,
            &mut meshes,
            &mut render,
            &mut mesh_pool,
            &visible_caches.incoming.set,
        );
    }

    // Абсолютные счётчики текущего кадра (панель показывает их без пересчёта).
    metrics.visible_blocks = render.active.len() as u32;
    // Обход всех детей блоков дорог (десятки тысяч). Он нужен только для
    // расширенной панели F3 и обновляется раз в 2 секунды.
    metrics.sprites_refresh_secs -= time.delta_secs();
    if metrics.extended && metrics.sprites_refresh_secs <= 0.0 {
        metrics.sprites_refresh_secs = 2.0;
        metrics.block_sprites = render
            .active
            .values()
            .filter_map(|block| terrain_blocks.get(block.entity).ok())
            .map(|children| children.len() as u32)
            .sum();
    }
    // Возвращаем изъятые каналы очищенными, но с ёмкостями: иначе HashSet'ы
    // дедупликации (и векторы) аллоцировались бы заново каждый кадр.
    dirty.clear();
    state.dirty_tiles = dirty;
}

/// Две видимые области: активная сцена и строящаяся сцена другого LOD.
/// Сетки блоков у них разные (16/32/64 тайлов), поэтому кэши раздельные.
#[derive(Default)]
pub(crate) struct VisibleCaches {
    active: VisibleCache,
    incoming: VisibleCache,
    /// Буфер списка невидимых блоков активной сцены (переиспользуется).
    stale: Vec<BlockPos>,
}

/// Пересобирает видимую область, если камера/окно/LOD изменились.
fn ensure_visible(
    cache: &mut VisibleCache,
    key: VisibleKey,
    step: i32,
    blocks_per_side: i32,
    world_tiles: i32,
    camera: &Transform,
    half_view: Vec2,
    margin: f32,
    near: f32,
    far: f32,
) {
    if cache.key == Some(key) {
        return;
    }
    let forward = camera.rotation * -Vec3::Z;
    let view_center = camera.translation + forward * (-camera.translation.z / forward.z);
    let view_center = view_center.truncate();
    cache.blocks.clear();
    let cull = ViewCull::new(camera, half_view, margin, near, far, world_tiles, step);
    cull.collect(
        0,
        0,
        blocks_per_side,
        blocks_per_side,
        &mut cache.blocks,
    );
    // Строим недостающие блоки от центра экрана наружу. Ключ кэшируется:
    // сравнение идёт по целым битам, без повторного `block_distance_sq`.
    cache.blocks.sort_by_cached_key(|block| {
        block_distance_sq(*block, view_center, step).to_bits()
    });
    cache.set.clear();
    cache.set.extend(cache.blocks.iter().copied());
    cache.key = Some(key);
}

/// Бюджет построения блоков за кадр. Стоимость меша — это в первую очередь
/// число просканированных тайлов (`step²`: вид и средняя высота каждой
/// ячейки), поэтому бюджет считается в тайлах, а не в блоках: на дальних
/// LOD один блок — сотни тысяч тайлов, и «4 блока за кадр» там означали бы
/// многомиллисекундные рывки. Потолок по числу блоков держит стоимость
/// сущностей и вершин.
fn build_budget(step: i32) -> usize {
    const TILES_PER_FRAME: i32 = 1 << 18;
    (TILES_PER_FRAME / (step * step).max(1)).clamp(1, BUILD_BLOCKS_MAX as i32) as usize
}

/// Параметры dirty-обновлений для LOD. На LOD ≤ 2 очередь обрабатывается
/// целиком и сразу; дальше — по таблице.
fn dirty_flush_rate(lod: u32) -> DirtyFlushRate {
    if lod <= 2 {
        DirtyFlushRate {
            interval_secs: 0.0,
            tiles: usize::MAX,
        }
    } else {
        DIRTY_FLUSH_RATES[((lod - 3) as usize).min(DIRTY_FLUSH_RATES.len() - 1)]
    }
}

/// Удаляет строящуюся сцену нового LOD (отмена перехода или перезапуск).
fn drop_incoming(
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    render: &mut TerrainRender,
    pool: &mut MeshBufferPool,
) {
    if let Some(incoming) = render.incoming.take() {
        for (_, block) in incoming.blocks {
            despawn_block(commands, meshes, pool, block);
        }
    }
}

/// Атомарно подменяет активную сцену строящейся: старая удаляется, новая
/// становится текущей. Блоки за пределами видимой области не переносятся.
fn promote_incoming(
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    render: &mut TerrainRender,
    pool: &mut MeshBufferPool,
    visible: &HashSet<BlockPos>,
) {
    let Some(incoming) = render.incoming.take() else {
        return;
    };
    for (_, block) in render.active.drain() {
        despawn_block(commands, meshes, pool, block);
    }
    for (pos, block) in incoming.blocks {
        if !visible.contains(&pos) {
            despawn_block(commands, meshes, pool, block);
        } else {
            commands.entity(block.entity).insert(Visibility::Visible);
            render.active.insert(pos, block);
        }
    }
    render.lod = incoming.lod;
}

/// Удаляет все сцены (при перегенерации мира или уходе мира с экрана).
fn clear_all_blocks(
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    render: &mut TerrainRender,
    pool: &mut MeshBufferPool,
) {
    for (_, block) in render.active.drain() {
        despawn_block(commands, meshes, pool, block);
    }
    drop_incoming(commands, meshes, render, pool);
}

/// Перестраивает terrain-блоки, содержащие изменённые тайлы, и блоки справа
/// или сверху, чьи видимые боковые грани зависят от изменённой высоты.
/// Размер блока берётся из LOD сцены: на LOD 0 правка пересобирает меш
/// чанка 16×16, а не блок 64×64. Вне бюджета построения: видимость правки
/// должна быть мгновенной на ближних LOD; на дальних частые вызовы
/// разрежает очередь `pending_terrain`.
fn rebuild_dirty_blocks(
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    sprite_assets: &mut super::sprites::WorldSpriteAssets,
    world: &World,
    material: &TerrainMaterialHandle,
    with_color: bool,
    camera_rotation: Quat,
    atlases: &TextureAtlases,
    font: &Res<UiFont>,
    dirty: &[TilePos],
    render: &mut TerrainRender,
    metrics: &mut RenderMetrics,
    lens_tints: &HashMap<ChunkPos, [f32; 4]>,
    scratch: &mut BlockMeshScratch,
    pool: &mut MeshBufferPool,
) {
    let active_lod = render.lod;
    rebuild_dirty_scene(
        &mut render.active,
        active_lod,
        false,
        commands,
        meshes,
        materials,
        sprite_assets,
        world,
        material,
        with_color,
        camera_rotation,
        atlases,
        font,
        dirty,
        metrics,
        lens_tints,
        scratch,
        pool,
    );
    if let Some(incoming) = render.incoming.as_mut() {
        let lod = incoming.lod;
        rebuild_dirty_scene(
            &mut incoming.blocks,
            lod,
            true,
            commands,
            meshes,
            materials,
            sprite_assets,
            world,
            material,
            with_color,
            camera_rotation,
            atlases,
            font,
            dirty,
            metrics,
            lens_tints,
            scratch,
            pool,
        );
    }
}

/// Пересобирает затронутые блоки одной сцены (сетка block-позиций своя).
fn rebuild_dirty_scene(
    scene: &mut HashMap<BlockPos, BuiltBlock>,
    scene_lod: u32,
    hidden: bool,
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    sprite_assets: &mut super::sprites::WorldSpriteAssets,
    world: &World,
    material: &TerrainMaterialHandle,
    with_color: bool,
    camera_rotation: Quat,
    atlases: &TextureAtlases,
    font: &Res<UiFont>,
    dirty: &[TilePos],
    metrics: &mut RenderMetrics,
    lens_tints: &HashMap<ChunkPos, [f32; 4]>,
    scratch: &mut BlockMeshScratch,
    pool: &mut MeshBufferPool,
) {
    let step = block_tiles_for_lod(scene_lod);
    // Буферы берутся из scratch и возвращаются обратно после перестройки:
    // LOD-0 правки рельефа случаются часто, аллокация HashSet на каждую —
    // заметный мусор для аллокатора.
    let mut blocks = std::mem::take(&mut scratch.blocks);
    blocks.clear();
    blocks.reserve(dirty.len());
    for tile in dirty {
        let block = BlockPos {
            x: tile.x.div_euclid(step),
            y: tile.y.div_euclid(step),
        };
        blocks.insert(block);
        // Изменённая высота на краю блока видна в боковой грани соседа
        // справа/сверху (камера смотрит только на −X/−Y).
        let local_x = tile.x.rem_euclid(step);
        let local_y = tile.y.rem_euclid(step);
        if local_x == step - 1 {
            blocks.insert(BlockPos { x: block.x + 1, y: block.y });
        }
        if local_y == step - 1 {
            blocks.insert(BlockPos { x: block.x, y: block.y + 1 });
        }
    }

    // Видимость задаётся при спавне: блоки incoming-сцены не должны
    // показываться до промоушена, а отдельный `insert(Visibility::Hidden)`
    // после сборки — лишняя команда и лишнее прохождение очереди.
    let visibility = if hidden {
        Visibility::Hidden
    } else {
        Visibility::Visible
    };

    for pos in blocks.iter().copied() {
        // Fallback-блок — дешёвый placeholder: его заменит incoming-сцена
        // или бюджетная достройка. Полная сборка здесь вернула бы декор
        // старого LOD посреди отдаления (именно это и давало десятки тысяч
        // спрайтов при массовых правках рельефа).
        let Some(current) = scene.get(&pos) else {
            continue;
        };
        if current.fallback {
            continue;
        }
        let lod = current.lod;
        let Some(old) = scene.remove(&pos) else { continue };

        despawn_block(commands, meshes, pool, old);

        let built = build_block(
            commands, meshes, materials, sprite_assets, world, material,
            with_color, camera_rotation, atlases, font, metrics, pos, lod,
            visibility, lens_tints, scratch, pool,
        );
        scene.insert(pos, built);
        metrics.rebuilds += 1;
        
    }
    blocks.clear();
    scratch.blocks = blocks;
}

/// Обновляет декор (объекты и предметы) блоков с изменёнными тайлами, не
/// трогая terrain-меш: изменение объекта/предмета не меняет геометрию.
/// Дети блока снимаются целиком и спавнятся заново — тот же путь, что при
/// постройке блока. Декор рисуется только на LOD ≤ `DECOR_MAX_LOD`: на
/// дальних блоках и в fallback-блоках обновлять нечего.
fn refresh_decor(
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    sprite_assets: &mut super::sprites::WorldSpriteAssets,
    world: &World,
    camera_rotation: Quat,
    atlases: &TextureAtlases,
    font: &Res<UiFont>,
    decor: &[TilePos],
    render: &mut TerrainRender,
    scratch: &mut BlockMeshScratch,
) {
    refresh_decor_scene(
        &mut render.active,
        render.lod,
        commands,
        meshes,
        materials,
        sprite_assets,
        world,
        camera_rotation,
        atlases,
        font,
        decor,
        scratch,
    );
    if let Some(incoming) = render.incoming.as_mut() {
        let lod = incoming.lod;
        refresh_decor_scene(
            &mut incoming.blocks,
            lod,
            commands,
            meshes,
            materials,
            sprite_assets,
            world,
            camera_rotation,
            atlases,
            font,
            decor,
            scratch,
        );
    }
}

/// Пересобирает декор затронутых блоков одной сцены.
fn refresh_decor_scene(
    scene: &mut HashMap<BlockPos, BuiltBlock>,
    scene_lod: u32,
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    sprite_assets: &mut super::sprites::WorldSpriteAssets,
    world: &World,
    camera_rotation: Quat,
    atlases: &TextureAtlases,
    font: &Res<UiFont>,
    decor: &[TilePos],
    scratch: &mut BlockMeshScratch,
) {
    let step = block_tiles_for_lod(scene_lod);
    let mut blocks = std::mem::take(&mut scratch.blocks);
    blocks.clear();
    blocks.reserve(decor.len());
    for tile in decor {
        blocks.insert(BlockPos {
            x: tile.x.div_euclid(step),
            y: tile.y.div_euclid(step),
        });
    }
    for &block in &blocks {
        if let Some(built) = scene.get_mut(&block) {
            refresh_block_decor(
                built, commands, meshes, materials, sprite_assets, world,
                camera_rotation, atlases, font, block, step,
            );
        }
    }
    blocks.clear();
    scratch.blocks = blocks;
}

/// Пересобирает детей одного блока (объекты и предметы на земле).
fn refresh_block_decor(
    built: &mut BuiltBlock,
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    sprite_assets: &mut super::sprites::WorldSpriteAssets,
    world: &World,
    camera_rotation: Quat,
    atlases: &TextureAtlases,
    font: &Res<UiFont>,
    block: BlockPos,
    step: i32,
) {
    if built.fallback || !decor_visible_at(built.lod) {
        return;
    }
    let Ok(mut entity) = commands.get_entity(built.entity) else {
        return;
    };
    entity.despawn_related::<Children>();
    // Старые батч-меши декора больше не используются: без явного remove
    // Assets<Mesh> копил бы их при каждой правке растительности/предметов.
    for handle in built.decor_meshes.drain(..) {
        meshes.remove(&handle);
    }
    let origin = block_origin(block, step);
    let handles = spawn_block_decor(
        &mut entity, meshes, materials, sprite_assets, world, block, step, origin, camera_rotation,
        atlases, &font.0,
    );
    built.decor_meshes = handles;
}

/// Деспавнит сущность блока, возвращает буферы меша в пул и освобождает
/// сам меш. У fallback-заглушки `mesh` пуст: её меш общий и живёт в кэше.
pub(crate) fn despawn_block(
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    pool: &mut MeshBufferPool,
    block: BuiltBlock,
) {
    commands.entity(block.entity).despawn();
    for handle in &block.decor_meshes {
        meshes.remove(handle);
    }
    let Some(handle) = block.mesh else {
        return;
    };
    if let Some(mesh) = meshes.remove(&handle) {
        // RENDER_WORLD-меши после extraction уже без атрибутов: возвращать в пул нечего.
        if mesh.asset_usage.contains(RenderAssetUsages::MAIN_WORLD) {
            pool.reclaim(mesh);
        }
    }
}

/// Спавнит сущность блока одним бандлом: базовые компоненты и, если у блока
/// есть меш, `Mesh3d` с материалом. Один `spawn` вместо `spawn` + два `insert`: 
/// сущность сразу попадает в целевой архетип, без промежуточных миграций 
/// (блоков сотни, на переходах LOD — пачки, + ничем не ограниченные fallback-блоки).
///
/// `MeshMaterial3d` типизирован материалом, поэтому ветки Lens/Shade разные.
/// Без меша материал не нужен: рисовать нечего.
fn spawn_block_entity<'a>(
    commands: &'a mut Commands,
    transform: Transform,
    mesh: Option<&Handle<Mesh>>,
    material: &TerrainMaterialHandle,
    visibility: Visibility,
    aabb: Aabb,
) -> EntityCommands<'a> {
    // Границы блока известны из его геометрии (а не из вершин меша), поэтому
    // `NoAutoAabb` избавляет `calculate_bounds` от обхода всех вершин при
    // каждой пересборке. `Aabb` задаётся с запасом по высоте и не может
    // отсечь видимую геометрию.
    let base = (transform, visibility, TerrainBlock, aabb, NoAutoAabb);
    match (mesh, material) {
        (Some(mesh), TerrainMaterialHandle::Lens(handle)) => commands.spawn((
            base,
            Mesh3d(mesh.clone()),
            MeshMaterial3d(handle.clone()),
        )),
        (Some(mesh), TerrainMaterialHandle::Shade(handle)) => commands.spawn((
            base,
            Mesh3d(mesh.clone()),
            MeshMaterial3d(handle.clone()),
        )),
        (None, _) => commands.spawn(base),
    }
}

/// Строит один блок: меш по LOD, сущность с материалом и объекты блока.
fn build_block(
    commands: &mut Commands,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    sprite_assets: &mut super::sprites::WorldSpriteAssets,
    world: &World,
    material: &TerrainMaterialHandle,
    with_color: bool,
    camera_rotation: Quat,
    atlases: &TextureAtlases,
    font: &Res<UiFont>,
    metrics: &mut RenderMetrics,
    block: BlockPos,
    lod: u32,
    visibility: Visibility,
    lens_tints: &HashMap<ChunkPos, [f32; 4]>,
    scratch: &mut BlockMeshScratch,
    pool: &mut MeshBufferPool,
) -> BuiltBlock {
    let started = std::time::Instant::now();
    let step = block_tiles_for_lod(lod);
    let mesh = build_block_mesh_cached(
        world, block, lod, step, with_color, atlases.tile_uv(), scratch, pool,
    )
    .map(|mut mesh| {
        if with_color && lod <= 4 && block_has_lens_tint(block, step, lens_tints) {
            set_block_lens_colors(&mut mesh, block, step, lens_tints);
        }
        meshes.add(mesh)
    });
    metrics.mesh_build_ms += started.elapsed().as_secs_f32() * 1000.0;
    let origin = block_origin(block, step);
    // Локальные границы меша: [0, step·тайл] по x/y и [0, MAX_WORLD_HEIGHT]
    // по z. Верхняя граница с запасом: высоты мира ограничены
    // `MAX_WORLD_HEIGHT`, поэтому отсечения видимой геометрии не будет.
    let block_size = step as f32 * WORLD_TILE_SIZE;
    let aabb = Aabb::from_min_max(
        Vec3::ZERO,
        Vec3::new(block_size, block_size, MAX_WORLD_HEIGHT),
    );

    let mut entity = spawn_block_entity(
        commands,
        Transform::from_translation(origin),
        mesh.as_ref(),
        material,
        visibility,
        aabb,
    );
    // Объекты рисуются только вплотную к камере: дальше они мельче ячейки
    // сетки, а их количество на большой карте растёт квадратично.
    let decor_meshes = if decor_visible_at(lod) {
        spawn_block_decor(
            &mut entity, meshes, materials, sprite_assets, world, block, step, origin,
            camera_rotation, atlases, &font.0,
        )
    } else {
        Vec::new()
    };
    BuiltBlock {
        entity: entity.id(),
        mesh,
        decor_meshes,
        lod,
        fallback: false,
    }
}

fn block_has_lens_tint(block: BlockPos, step: i32, tints: &HashMap<ChunkPos, [f32; 4]>) -> bool {
    let chunks_per_block = (step / CHUNK_SIZE as i32).max(1);
    let chunk_x0 = (block.x * step).div_euclid(CHUNK_SIZE as i32);
    let chunk_y0 = (block.y * step).div_euclid(CHUNK_SIZE as i32);
    let chunk_x1 = chunk_x0 + chunks_per_block;
    let chunk_y1 = chunk_y0 + chunks_per_block;
    if tints.len() < (chunks_per_block * chunks_per_block) as usize {
        // Ключей меньше, чем ячеек блока: обойти сами ключи дешевле, чем
        // делать хэш-поиск на каждую ячейку.
        tints.keys().any(|chunk| {
            let x = chunk.x as i32;
            let y = chunk.y as i32;
            x >= chunk_x0 && x < chunk_x1 && y >= chunk_y0 && y < chunk_y1
        })
    } else {
        (0..chunks_per_block).any(|y| {
            (0..chunks_per_block).any(|x| {
                tints.contains_key(&ChunkPos {
                    x: (chunk_x0 + x) as u32,
                    y: (chunk_y0 + y) as u32,
                })
            })
        })
    }
}

fn build_fallback_block(
    commands: &mut Commands,
    render: &mut TerrainRender,
    meshes: &mut Assets<Mesh>,
    world: &World,
    material: &TerrainMaterialHandle,
    block: BlockPos,
    lod: u32,
    with_color: bool,
    tile_uv: &[[f32; 4]],
    counts: &mut Vec<u32>,
) -> BuiltBlock {
    let step = block_tiles_for_lod(lod);
    let surface = fallback_block_surface(world, block, step, counts);
    // Меш общий на вид тайла (единичный квад), поэтому в `BuiltBlock::mesh`
    // его нет: `despawn_block` не должен удалять ассет из кэша.
    let mesh = surface.as_ref().map(|surface| {
        render
            .fallback_quads
            .handle(meshes, surface.index, with_color, tile_uv)
    });
    // Размер и высота заглушки — в Transform: сам меш единичный.
    let transform = match &surface {
        Some(surface) => Transform::from_translation(
            block_origin(block, step) + Vec3::Z * surface.elevation,
        )
        .with_scale(Vec3::new(
            surface.width_tiles * WORLD_TILE_SIZE,
            surface.height_tiles * WORLD_TILE_SIZE,
            1.0,
        )),
        None => Transform::from_translation(block_origin(block, step)),
    };
    // Fallback-блок всегда принадлежит активной сцене: видимость по умолчанию
    // (`Inherited` для root-сущности = видима).
    // Заглушка — единичный квад [0,1]² на z = 0; масштаб задаёт Transform.
    let aabb = Aabb::from_min_max(Vec3::ZERO, Vec3::new(1.0, 1.0, 0.0));
    let entity = spawn_block_entity(
        commands,
        transform,
        mesh.as_ref(),
        material,
        Visibility::default(),
        aabb,
    );
    BuiltBlock {
        entity: entity.id(),
        mesh: None,
        decor_meshes: Vec::new(),
        // LOD fallback-блока — реальный LOD сетки: по нему выводится размер
        // блока (шаг) и решается, нужна ли полная пересборка.
        lod,
        fallback: true,
    }
}

/// Данные плоской заглушки блока, не зависящие от меша: доминирующий вид
/// тайла, средняя высота и размер участка у края мира.
struct FallbackSurface {
    index: u8,
    elevation: f32,
    width_tiles: f32,
    height_tiles: f32,
}

fn fallback_block_surface(
    world: &World,
    block: BlockPos,
    step: i32,
    counts: &mut Vec<u32>,
) -> Option<FallbackSurface> {
    let sample_step = (step / 8).max(1);
    let base_x = block.x * step;
    let base_y = block.y * step;
    let world_tiles = world.size.tiles() as i32;
    let tile_kinds = TileType::non_empty_count();
    // Счётчики видов — из общего scratch: при массовом заполнении вида это
    // тысячи placeholder'ов, и вектор на каждый — лишний мусор для аллокатора.
    counts.clear();
    counts.resize(tile_kinds, 0);

    for y in (0..step).step_by(sample_step as usize) {
        for x in (0..step).step_by(sample_step as usize) {
            let tile = TilePos {
                x: base_x + x,
                y: base_y + y,
            };
            if tile.x >= world_tiles || tile.y >= world_tiles {
                continue;
            }
            if let Some(index) = tile_atlas_index(world.terrain_kind(tile)) {
                counts[index as usize] += 1;
            }
        }
    }
    // `dominant_atlas_index` уже возвращает индекс атласа: обратное
    // превращение в `TileType` и снова в индекс было лишним round-trip.
    let index = dominant_atlas_index(counts)?;
    Some(FallbackSurface {
        index,
        elevation: height_to_world(cell_height(world, base_x, base_y, step, world_tiles)),
        width_tiles: (world_tiles - base_x).clamp(0, step) as f32,
        height_tiles: (world_tiles - base_y).clamp(0, step) as f32,
    })
}

/// Единичный квад заглушки: UV вида тайла, `UV_1 = [0,1]` (верхняя грань,
/// контактная тень выключена). Масштаб и высота задаются Transform'ом.
fn fallback_quad_mesh(index: u8, with_color: bool, tile_uv: &[[f32; 4]]) -> Mesh {
    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    );
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ],
    );
    if with_color {
        mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, vec![[1.0; 4]; 4]);
    }
    mesh.insert_attribute(
        Mesh::ATTRIBUTE_UV_0,
        atlas_uv_coordinates(tile_uv[index as usize]).to_vec(),
    );
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_1, vec![[0.0, 1.0]; 4]);
    mesh.insert_indices(Indices::U16([0, 1, 2, 0, 2, 3].into()));
    // Нормали не считаем: материал terrain unlit (см. ensure_ground_material),
    // шейдер без атрибута нормали компилируется без VERTEX_NORMALS.
    mesh
}

/// Сколько блоков по стороне нужно для мира из `tiles` тайлов.
fn blocks_per_side(tiles: i32, step: i32) -> i32 {
    (tiles + step - 1) / step
}

/// Предпосчитанные данные отсечения видимой области. Оси камеры и границы
/// вида одинаковы для всех узлов квадродерева, поэтому считаются один раз
/// на `ensure_visible`.
struct ViewCull {
    cam: Vec3,
    right: Vec3,
    up: Vec3,
    forward: Vec3,
    /// Покомпонентные `abs` осей: полуразмер AABB проецируется ими без выбора углов.
    right_abs: Vec3,
    up_abs: Vec3,
    forward_abs: Vec3,
    half_view: Vec2,
    margin: f32,
    near: f32,
    far: f32,
    world_tiles: i32,
    step: i32,
}

impl ViewCull {
    fn new(
        camera: &Transform,
        half_view: Vec2,
        margin: f32,
        near: f32,
        far: f32,
        world_tiles: i32,
        step: i32,
    ) -> Self {
        let right = camera.rotation * Vec3::X;
        let up = camera.rotation * Vec3::Y;
        let forward = camera.rotation * -Vec3::Z;
        Self {
            cam: camera.translation,
            right,
            up,
            forward,
            right_abs: right.abs(),
            up_abs: up.abs(),
            forward_abs: forward.abs(),
            half_view,
            margin,
            near,
            far,
            world_tiles,
            step,
        }
    }
    /// Проекция AABB участка на ось камеры: `(low, high)`. Центр и
    /// полуразмер дают тот же диапазон, что выбор min/max по знаку оси,
    /// но без ветвлений.
    fn projected(&self, axis: Vec3, axis_abs: Vec3, offset: Vec3, half: Vec3) -> (f32, f32) {
        let mid = axis.dot(offset);
        let radius = axis_abs.dot(half);
        (mid - radius, mid + radius)
    }

    /// Пересечение участка с видом и признак «целиком внутри». Второй флаг
    /// позволяет добавить весь прямоугольник без обхода потомков.
    fn region(&self, bx0: i32, by0: i32, bx1: i32, by1: i32) -> (bool, bool) {
        let min = Vec3::new(
            (bx0 * self.step) as f32 * WORLD_TILE_SIZE,
            (by0 * self.step) as f32 * WORLD_TILE_SIZE,
            0.0,
        );
        let max = Vec3::new(
            (bx1 * self.step).min(self.world_tiles) as f32 * WORLD_TILE_SIZE,
            (by1 * self.step).min(self.world_tiles) as f32 * WORLD_TILE_SIZE,
            MAX_WORLD_HEIGHT,
        );
        let center = (min + max) * 0.5;
        let half = (max - min) * 0.5;
        let offset = center - self.cam;

        let (screen_left, screen_right) = self.projected(self.right, self.right_abs, offset, half);
        let (screen_bottom, screen_top) = self.projected(self.up, self.up_abs, offset, half);
        let (depth_near, depth_far) = self.projected(self.forward, self.forward_abs, offset, half);

        let left = -self.half_view.x - self.margin;
        let right = self.half_view.x + self.margin;
        let bottom = -self.half_view.y - self.margin;
        let top = self.half_view.y + self.margin;

        let intersects = screen_right >= left
            && screen_left <= right
            && screen_top >= bottom
            && screen_bottom <= top
            && depth_far >= self.near
            && depth_near <= self.far;
        let fully_inside = screen_left >= left
            && screen_right <= right
            && screen_bottom >= bottom
            && screen_top <= top
            && depth_near >= self.near
            && depth_far <= self.far;
        (intersects, fully_inside)
    }

    fn collect(&self, bx0: i32, by0: i32, bx1: i32, by1: i32, visible: &mut Vec<BlockPos>) {
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        let (intersects, fully_inside) = self.region(bx0, by0, bx1, by1);
        if !intersects {
            return;
        }
        // Участок целиком в виде — все его блоки видимы, обход не нужен.
        if fully_inside {
            for by in by0..by1 {
                for bx in bx0..bx1 {
                    visible.push(BlockPos { x: bx, y: by });
                }
            }
            return;
        }
        if bx1 - bx0 == 1 && by1 - by0 == 1 {
            visible.push(BlockPos { x: bx0, y: by0 });
            return;
        }

        let mid_x = bx0 + (bx1 - bx0 + 1) / 2;
        let mid_y = by0 + (by1 - by0 + 1) / 2;
        // Пустые диапазоны (сторона 1) не рекурсируют: их проверка заведомо
        // дала бы false.
        for (x0, x1) in [(bx0, mid_x), (mid_x, bx1)] {
            if x0 >= x1 {
                continue;
            }
            for (y0, y1) in [(by0, mid_y), (mid_y, by1)] {
                if y0 >= y1 {
                    continue;
                }
                self.collect(x0, y0, x1, y1, visible);
            }
        }
    }
}

/// Начало блока в координатах 3D-сетки. `step` — сторона блока в тайлах
/// (зависит от LOD сцены).
pub(crate) fn block_origin(block: BlockPos, step: i32) -> Vec3 {
    Vec3::new(
        (block.x * step) as f32,
        (block.y * step) as f32,
        0.0,
    ) * WORLD_TILE_SIZE
}

/// Квадрат расстояния от центра блока до точки (для порядка построения).
fn block_distance_sq(block: BlockPos, point: Vec2, step: i32) -> f32 {
    let base = Vec2::new(
        (block.x * step) as f32,
        (block.y * step) as f32,
    );
    let center = (base + Vec2::splat(step as f32 * 0.5)) * WORLD_TILE_SIZE;
    center.distance_squared(point)
}

/// Подбирает LOD так, чтобы агрегированная ячейка была не меньше `TARGET_CELL_PX`.
pub(crate) fn lod_for_scale(scale: f32) -> u32 {
    let ratio = (TARGET_CELL_PX * scale / TILE_SIZE).max(1.0);
    let lod = ratio.log2().ceil();
    if lod <= 0.0 {
        0
    } else {
        (lod as u32).min(MAX_LOD)
    }
}

/// Решение по переходу LOD на этот кадр.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LodTransition {
    /// Перехода нет: активный LOD совпадает с желаемым.
    None,
    /// Камера вернулась к активному LOD — строящуюся сцену отменяем.
    Cancel,
    /// Продолжаем строить сцену желаемого LOD.
    Continue,
    /// Желаемый LOD сменился в процессе строительства — начинаем заново.
    Start,
}

/// Сопоставляет желаемый LOD камеры, активный LOD и LOD строящейся сцены.
pub(crate) fn lod_transition_for(
    desired: u32,
    active: u32,
    incoming: Option<u32>,
) -> LodTransition {
    match (desired == active, incoming) {
        (true, None) => LodTransition::None,
        (true, Some(_)) => LodTransition::Cancel,
        (false, Some(lod)) if lod == desired => LodTransition::Continue,
        (false, _) => LodTransition::Start,
    }
}

/// Переиспользуемые буферы сборки меша блока: `counts` и `kinds` не
/// зависят от конкретного блока и при массовой перестройке LOD не должны
/// заново выделяться на каждый блок.
#[derive(Default)]
pub(crate) struct BlockMeshScratch {
    counts: Vec<u32>,
    /// Индекс атласа ячейки (`tile_atlas_index`), `None` — пусто/не рисуется.
    /// Хранится сразу индексом: второй проход не гоняет его через `TileType`.
    kinds: Vec<Option<u8>>,
    /// Высоты ячеек блока в мировых единицах с рамкой по левому/нижнему краю:
    /// `stride = cells + 1`, ячейка `(cx, cy)` лежит в
    /// `(cy + 1) * stride + (cx + 1)`. Рамка заранее хранит высоту соседа за
    /// границей блока (море/пусто/рельеф), чтобы горячий проход не ходил в
    /// мир повторно. Угол рамки не используется.
    elev: Vec<f32>,
    /// Множество затронутых блоков при dirty-перестройке (не выделяется
    /// на каждую правку тайла).
    blocks: HashSet<BlockPos>,
}

/// Пул вершинных буферов terrain-мешей. `Mesh` владеет своими `Vec`, поэтому
/// при удалении блока атрибуты извлекаются обратно (`despawn_block`) и
/// используются для следующего меша. Без пула каждая пересборка LOD-0 блока
/// аллоцировала позиции/UV/индексы/цвет заново.
///
/// Наборов несколько: при сборке сцены нового LOD блоки строятся пачкой,
/// и одного набора не хватало — буферы аллоцировались почти на каждый меш.
/// Пул небольшой: набор — это ≤ 3072 вершины (~100 КБ), 8 наборов < 1 МБ.
#[derive(Default)]
pub(crate) struct MeshBufferPool {
    free: Vec<MeshBuffers>,
}

impl MeshBufferPool {
    /// Забирает буферы под новую сборку (они пустеют, ёмкость сохраняется).
    fn take(&mut self) -> MeshBuffers {
        self.free.pop().unwrap_or_default()
    }

    /// Возвращает буферы в пул; сверх предела — просто отпускает.
    fn give(&mut self, buffers: MeshBuffers) {
        if self.free.len() < MAX_POOLED_MESHES {
            self.free.push(buffers);
        }
    }

    /// Возвращает буферы удалённого меша в пул.
    fn reclaim(&mut self, mut mesh: Mesh) {
        let positions = match mesh.remove_attribute(Mesh::ATTRIBUTE_POSITION) {
            Some(VertexAttributeValues::Float32x3(values)) => values,
            _ => Vec::new(),
        };
        let uvs = match mesh.remove_attribute(Mesh::ATTRIBUTE_UV_0) {
            Some(VertexAttributeValues::Float32x2(values)) => values,
            _ => Vec::new(),
        };
        let uv_b = match mesh.remove_attribute(Mesh::ATTRIBUTE_UV_1) {
            Some(VertexAttributeValues::Float32x2(values)) => values,
            _ => Vec::new(),
        };
        let colors = match mesh.remove_attribute(Mesh::ATTRIBUTE_COLOR) {
            Some(VertexAttributeValues::Float32x4(values)) => values,
            _ => Vec::new(),
        };
        let indices = match mesh.indices_mut().map(|indices| {
            std::mem::replace(indices, Indices::U16(Vec::new()))
        }) {
            Some(Indices::U16(values)) => values,
            _ => Vec::new(),
        };
        if positions.capacity() == 0 {
            // Нечего переиспользовать (пустой/чужой меш).
            return;
        }
        self.give(MeshBuffers {
            positions,
            uvs,
            uv_b,
            indices,
            colors,
        });
    }
}

/// Сколько наборов вершинных буферов держим между сборками.
const MAX_POOLED_MESHES: usize = 8;

/// Буферы одной сборки, изъятые из пула.
#[derive(Default)]
struct MeshBuffers {
    positions: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    uv_b: Vec<[f32; 2]>,
    indices: Vec<u16>,
    colors: Vec<[f32; 4]>,
}

/// Публичная обёртка без внешнего scratch — для тестов и разовых вызовов.
#[cfg(test)]
pub(crate) fn build_block_mesh(
    world: &World,
    block: BlockPos,
    lod: u32,
    tile_uv: &[[f32; 4]],
) -> Option<Mesh> {
    let step = block_tiles_for_lod(lod);
    build_block_mesh_cached(
        world,
        block,
        lod,
        step,
        true,
        tile_uv,
        &mut BlockMeshScratch::default(),
        &mut MeshBufferPool::default(),
    )
}

/// Строит меш блока с переиспользованием рабочих буферов. `step` — сторона
/// блока в тайлах для данного LOD (16/32/64/…): на ближнем LOD dirty-правка
/// пересобирает только меш чанка.
pub(crate) fn build_block_mesh_cached(
    world: &World,
    block: BlockPos,
    lod: u32,
    step: i32,
    with_color: bool,
    tile_uv: &[[f32; 4]],
    scratch: &mut BlockMeshScratch,
    pool: &mut MeshBufferPool,
) -> Option<Mesh> {
    // CPU-копия вершин в MainWorld нужна только линзам (они перекрашивают
    // меш после постройки) и LOD 0 (там правка тайла пересобирает блок
    // часто, и буферы ходят через пул). На дальних LOD без линз меш живёт
    // только в RENDER_WORLD: иначе каждый видимый блок держал бы в ОЗУ
    // полную копию вершин — на большой карте это десятки и сотни МБ.
    let keep_main = with_color || lod == 0;
    let cells = (step >> lod) as usize;
    let stride = cells + 1;
    let cell_tiles = 1_i32 << lod;
    let world_tiles = world.size.tiles() as i32;
    let base_x = block.x * step;
    let base_y = block.y * step;
    let tile_kinds = TileType::non_empty_count();
    // Один буфер счётчиков на весь блок: `cell_kind` очищает его на месте,
    // поэтому горячий путь не выделяет память на каждую ячейку.
    scratch.counts.clear();
    scratch.counts.resize(tile_kinds, 0);
    scratch.kinds.clear();
    scratch.kinds.resize(cells * cells, None);
    scratch.elev.clear();
    scratch.elev.resize(stride * stride, 0.0);
    let counts = &mut scratch.counts;
    let kinds = &mut scratch.kinds;
    let elev = &mut scratch.elev;

    // LOD 0: блок ровно совпадает с чанком (16×16), значит индексы ячеек
    // совпадают с линейными индексами тайлов чанка. Пер-ячеечный
    // `cell_surface` (поиск чанка, проверки границ, `counts.fill` по всем
    // видам и `dominant_atlas_index`) для 256 ячеек-однотайловок — лишняя
    // работа, а LOD 0 пересобирается чаще всех.
    const _: () = assert!(LOD0_BLOCK_TILES == CHUNK_SIZE as i32);
    let chunk_aligned = lod == 0
        && step == LOD0_BLOCK_TILES
        && base_x >= 0  &&  base_y >= 0
        && base_x + step <= world_tiles  &&  base_y + step <= world_tiles;

    // Высота ячейки в мировых единицах; пустая ячейка — 0.0 (в стенках она
    // не участвует, но как сосед даёт нулевую высоту).
    let elevation_of = |index: Option<u8>, height: u8| {
        if index.is_some() {
            height_to_world(height)
        } else {
            0.0
        }
    };

    if chunk_aligned {
        // Мир выровнен на чанк (`WorldSize`), поэтому блок целиком внутри
        // мира — это ровно один существующий чанк.
        let chunk = world.chunk(ChunkPos {
            x: block.x as u32,
            y: block.y as u32,
        });
        // `get` у `TerrainTiles`/`Heightmap` корректно отдаёт и `Uniform`
        // (см. chunk.rs/heightmap.rs), поэтому оба пути безопасны.
        if let (TerrainTiles::Uniform(kind), Some(height)) = (&chunk.terrain, chunk.heights.uniform_value()) {
            let index = tile_atlas_index(*kind);
            kinds.fill(index);
            let elevation = elevation_of(index, height);
            for cy in 0..cells {
                let row = (cy + 1) * stride + 1;
                elev[row..row + cells].fill(elevation);
            }
        } else {
            for cy in 0..cells {
                for cx in 0..cells {
                    let idx = cy * cells + cx;
                    let index = tile_atlas_index(chunk.terrain.get(idx));
                    kinds[idx] = index;
                    elev[(cy + 1) * stride + cx + 1] = elevation_of(index, chunk.heights.get(idx));
                }
            }
        }
    } else {
        for cy in 0..cells {
            for cx in 0..cells {
                let x0 = base_x + cx as i32 * cell_tiles;
                let y0 = base_y + cy as i32 * cell_tiles;
                let (index, height) = cell_surface(world, x0, y0, cell_tiles, world_tiles, counts);
                kinds[cy * cells + cx] = index;
                elev[(cy + 1) * stride + cx + 1] = elevation_of(index, height);
            }
        }
    }
    // Рамка: левый столбец (cx = −1) и нижняя строка (cy = −1).
    for cy in 0..cells {
        elev[(cy + 1) * stride] = border_elevation(
            world,
            base_x - cell_tiles,
            base_y + cy as i32 * cell_tiles,
            cell_tiles,
            world_tiles,
            counts,
        );
    }
    for cx in 0..cells {
        elev[cx + 1] = border_elevation(
            world,
            base_x + cx as i32 * cell_tiles,
            base_y - cell_tiles,
            cell_tiles,
            world_tiles,
            counts,
        );
    }
    // Буферы берутся из пула: при пересборке блоков их ёмкость переходит
    // от удалённых мешей, а не выделяется заново. Мешам без MainWorld-копии
    // пул бесполезен (после extraction атрибуты из MainWorld удаляются),
    // поэтому они стартуют с пустых буферов и не осушают пул.
    let MeshBuffers {
        mut positions,
        mut uvs,
        mut uv_b,
        mut indices,
        mut colors,
    } = if keep_main {
        pool.take()
    } else {
        MeshBuffers::default()
    };
    positions.clear();
    uvs.clear();
    uv_b.clear();
    indices.clear();
    colors.clear();
    // Точный размер буферов: без него Vec растёт реаллокациями (квад на
    // ячейку + до двух стенок), а при сборке новой сцены пул почти пуст.
    let mut quads = 0_usize;
    for cy in 0..cells {
        for cx in 0..cells {
            if kinds[cy * cells + cx].is_none() {
                continue;
            }
            let idx = (cy + 1) * stride + cx + 1;
            let elevation = elev[idx];
            quads += 1;
            if elev[idx - 1] < elevation {
                quads += 1;
            }
            if elev[idx - stride] < elevation {
                quads += 1;
            }
        }
    }
    positions.reserve(quads * 4);
    uvs.reserve(quads * 4);
    uv_b.reserve(quads * 4);
    indices.reserve(quads * 6);
    let mut push_quad = |points: [[f32; 3]; 4], texture_uvs: [[f32; 2]; 4], is_wall: bool| {
        let base = positions.len() as u16;
        positions.extend(points);
        uvs.extend(texture_uvs);
        // Порядок вершин квада: низ-низ-верх-верх для стенки; у верхней
        // грани wall_t = 1 и контактная тень не рисуется.
        uv_b.extend(if is_wall {
            [[0.0, 0.0], [0.0, 0.0], [0.0, 1.0], [0.0, 1.0]]
        } else {
            [[0.0, 1.0]; 4]
        });
        indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
    };
    let point = |x: f32, y: f32, elevation: f32| {
        [x * WORLD_TILE_SIZE, y * WORLD_TILE_SIZE, elevation]
    };
    for cy in 0..cells {
        for cx in 0..cells {
            let Some(index) = kinds[cy * cells + cx] else {
                continue;
            };
            let cell_elev = (cy + 1) * stride + cx + 1;
            let elevation = elev[cell_elev];
            let lx0 = cx as f32 * cell_tiles as f32;
            let ly0 = cy as f32 * cell_tiles as f32;
            let lx1 = lx0 + cell_tiles as f32;
            let ly1 = ly0 + cell_tiles as f32;
            let top_uv = atlas_uv_coordinates(tile_uv[index as usize]);

            push_quad(
                [
                    point(lx0, ly0, elevation),
                    point(lx1, ly0, elevation),
                    point(lx1, ly1, elevation),
                    point(lx0, ly1, elevation),
                ],
                top_uv,
                false,
            );
            // Очень низкие стенки (< 0.3 тайла) заливаем основным цветом
            // тайла: выборка одного текселя дешевле растянутого атласа. UV центра
            // считаем лениво — у большинства ячеек плоских стенок нет.
            // Соседи уже посчитаны в рамке: левый (col −1) и нижний (row −1).
            for (neighbor_elevation, edge) in [
                (elev[cell_elev - 1], 0_u8),
                (elev[cell_elev - stride], 2),
            ] {
                if neighbor_elevation >= elevation {
                    continue;
                }
                let wall = match edge {
                    0 => [
                        point(lx0, ly1, neighbor_elevation),
                        point(lx0, ly0, neighbor_elevation),
                        point(lx0, ly0, elevation),
                        point(lx0, ly1, elevation),
                    ],
                    _ => [
                        point(lx0, ly0, neighbor_elevation),
                        point(lx1, ly0, neighbor_elevation),
                        point(lx1, ly0, elevation),
                        point(lx0, ly0, elevation),
                    ],
                };
                let wall_uv = if elevation - neighbor_elevation < FLAT_WALL_MAX_WORLD {
                    let [u0, v0, u1, v1] = tile_uv[index as usize];
                    let center = [(u0 + u1) * 0.5, (v0 + v1) * 0.5];
                    [center; 4]
                } else {
                    top_uv
                };
                push_quad(wall, wall_uv, true);
            }
        }
    }

    if positions.is_empty() {
        // Пустой блок: вернуть буферы в пул (иначе ёмкость пропадёт).
        pool.give(MeshBuffers {
            positions,
            uvs,
            uv_b,
            indices,
            colors,
        });
        return None;
    }

    let mut mesh = Mesh::new(
        PrimitiveTopology::TriangleList,
        if keep_main {
            // Линзы перекрашивают вершины после extraction, а LOD 0 —
            // пересобирается через пул буферов, поэтому атрибуты остаются
            // в MainWorld до удаления блока.
            RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD
        } else {
            // Дальний план без линз: после загрузки в GPU CPU-копия не нужна.
            RenderAssetUsages::RENDER_WORLD
        },
    );
    let vertex_count = positions.len();
    // Меш блока не превышает 3072 вершин (16×16 ячеек × до 3 квадов):
    // u16-индексы вдвое компактнее u32 и меньше грузят индексовый буфер.
    debug_assert!(vertex_count <= u16::MAX as usize, "terrain block fits u16 indices");
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    if with_color {
        // Цвет вершины нужен только линзам; без них это 16 байт/вершину.
        colors.resize(vertex_count, [1.0; 4]);
        mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, colors);
    } else if !colors.is_empty() {
        // Цветовой буфер не понадобился. Не кладём его в пул в обёртке с
        // пустыми позициями: следующий `take` (LIFO) получил бы бесполезный
        // набор и аллоцировал positions/uvs заново. Просто отпускаем.
        drop(colors);
    }
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, uvs);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_1, uv_b);
    mesh.insert_indices(Indices::U16(indices));
    // Нормали не считаем: материал terrain unlit, освещение по нормалям
    // не считается, а без атрибута Bevy не включает VERTEX_NORMALS в шейдере.
    // Это ~2/3 стоимости сборки меша (профиль: compute_normals был 1.38%).
    Some(mesh)
}

/// Обновляет только цвета terrain-квадов, не меняя геометрию, UV или
/// глубину. При включённых линзах LOD не выше размера чанка, поэтому каждый
/// квад полностью принадлежит ровно одному чанку.
pub(crate) fn set_block_lens_colors(
    mesh: &mut Mesh,
    block: BlockPos,
    step: i32,
    tints: &HashMap<ChunkPos, [f32; 4]>,
) {
    let positions = mesh
        .attribute(Mesh::ATTRIBUTE_POSITION)
        .and_then(|attribute| attribute.as_float3())
        .expect("terrain mesh has float3 positions");
    assert_eq!(positions.len() % 4, 0, "terrain mesh consists of quads");
    let block_x = (block.x * step) as f32;
    let block_y = (block.y * step) as f32;
    let mut colors = Vec::with_capacity(positions.len());
    for quad in positions.as_chunks::<4>().0 {
        let center_x = quad.iter().map(|point| point[0]).sum::<f32>() / (4.0 * WORLD_TILE_SIZE) + block_x + 1e-4;
        let center_y = quad.iter().map(|point| point[1]).sum::<f32>() / (4.0 * WORLD_TILE_SIZE) + block_y + 1e-4;
        let tile = TilePos {
            x: center_x.floor() as i32,
            y: center_y.floor() as i32,
        };
        let chunk = ChunkPos {
            x: tile.x.div_euclid(CHUNK_SIZE as i32) as u32,
            y: tile.y.div_euclid(CHUNK_SIZE as i32) as u32,
        };
        let color = tints.get(&chunk).copied().unwrap_or([1.0; 4]);
        colors.extend([color; 4]);
    }
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, colors);
}

fn atlas_uv_coordinates(uv: [f32; 4]) -> [[f32; 2]; 4] {
    let [u0, v0, u1, v1] = uv;
    [[u0, v1], [u1, v1], [u1, v0], [u0, v0]]
}

/// Средняя высота участка для placeholder-блока: на дальних LOD блок
/// покрывает до 1024² тайлов, и честный обход был бы миллионом чтений на
/// каждую плоскую заглушку. Для заглушки достаточно сетки 8×8 по участку.
/// За пределами мира — уровень моря, чтобы у края не появлялся обрыв.
fn cell_height(world: &World, x0: i32, y0: i32, cell: i32, world_tiles: i32) -> u8 {
    let sample = if cell > 32 { (cell / 8) as usize } else { 1 };
    let mut sum = 0_u32;
    let mut count = 0_u32;
    for y in (0..cell).step_by(sample) {
        let ty = y0 + y;
        if ty < 0 || ty >= world_tiles { continue; }
        for x in (0..cell).step_by(sample) {
            let tx = x0 + x;
            if tx < 0 || tx >= world_tiles { continue; }
            if let Some(h) = world.height(TilePos { x: tx, y: ty }) {
                sum += u32::from(h);
                count += 1;
            }
        }
    }
    sum.checked_div(count)
        .map(|a| a as u8)
        .unwrap_or(crate::simulation::SEA_LEVEL)
}

/// Высота соседа за границей блока: за краем мира — уровень моря, пустая
/// ячейка — 0.0, иначе средняя высота участка.
fn border_elevation(
    world: &World,
    x0: i32,
    y0: i32,
    cell: i32,
    world_tiles: i32,
    counts: &mut [u32],
) -> f32 {
    let inside_world = x0 < world_tiles
        && y0 < world_tiles
        && x0 + cell > 0
        && y0 + cell > 0;
    if !inside_world {
        return super::isometric::SEA_WORLD_HEIGHT;
    }
    let (index, height) = cell_surface(world, x0, y0, cell, world_tiles, counts);
    if index.is_some() {
        height_to_world(height)
    } else {
        0.0
    }
}

/// Индекс атласа и средняя высота ячейки LOD. Оба слоя читаются одним
/// проходом: на дальних LOD это вдвое меньше чтений тайлов, чем два
/// независимых обхода (`cell_kind` + `cell_height`). За пределами мира
/// высота — море. Возвращается именно индекс атласа, а не `TileType`:
/// второй проход сборки меша рисует по индексу, и промежуточный тип был
/// бы лишним round-trip'ом на каждую ячейку.
fn cell_surface(
    world: &World,
    x0: i32,
    y0: i32,
    cell: i32,
    world_tiles: i32,
    counts: &mut [u32],
) -> (Option<u8>, u8) {
    let chunk_side = CHUNK_SIZE as i32;
    // Ячейка LOD 0–4 (1–16 тайлов) целиком лежит в одном чанке: берём
    // `TerrainTiles`/`Heightmap` один раз и читаем тайлы напрямую.
    if cell <= chunk_side
        && x0 >= 0  &&  y0 >= 0
        && x0 + cell <= world_tiles  &&  y0 + cell <= world_tiles
        && x0 % chunk_side + cell <= chunk_side  &&  y0 % chunk_side + cell <= chunk_side
    {
        // После проверки границ координаты неотрицательны: беззнаковые
        // деление/остаток на степень двойки компилируются в сдвиг и маску.
        let wx = x0 as u32;
        let wy = y0 as u32;
        let chunk_size = CHUNK_SIZE as u32;
        let chunk = world.chunk(ChunkPos {
            x: wx / chunk_size,
            y: wy / chunk_size,
        });
        let local_x = (wx % chunk_size) as usize;
        let local_y = (wy % chunk_size) as usize;
        let height_uniform = chunk.heights.uniform_value();

        // Ячейка из одного тайла (LOD 0 и соседние клетки по краю блока):
        // счётчики видов и выбор доминанты не нужны — сразу индекс атласа.
        if cell == 1 {
            let idx = local_y * CHUNK_SIZE + local_x;
            let height = height_uniform.unwrap_or_else(|| chunk.heights.get(idx));
            return (tile_atlas_index(chunk.terrain.get(idx)), height);
        }
        let terrain_uniform = match &chunk.terrain {
            TerrainTiles::Uniform(kind) => Some(*kind),
            TerrainTiles::Full(_) => None,
        };
        if let (Some(kind), Some(height)) = (terrain_uniform, height_uniform) {
            return (tile_atlas_index(kind), height);
        }
        if let Some(kind) = terrain_uniform {
            // Вид один на всю ячейку; нужна только средняя высота.
            let width = cell as usize;
            let mut sum = 0_u32;
            match &chunk.heights {
                Heightmap::Uniform(height) => return (tile_atlas_index(kind), *height),
                Heightmap::Full(tiles) => {
                    for y in 0..width {
                        let row = (local_y + y) * CHUNK_SIZE + local_x;
                        for &value in &tiles[row..row + width] {
                            sum += u32::from(value);
                        }
                    }
                }
            }
            return (
                tile_atlas_index(kind),
                (sum / (width * width) as u32) as u8,
            );
        }

        // Вид неоднородный. Читаем срезы `Full`-слоёв напрямую: `get` в
        // цикле делал match и проверку границ на каждый тайл.
        let TerrainTiles::Full(kind_tiles) = &chunk.terrain else {
            unreachable!("terrain is Full after the uniform branch");
        };
        let width = cell as usize;
        counts.fill(0);
        for y in 0..width {
            let row = (local_y + y) * CHUNK_SIZE + local_x;
            for &kind in &kind_tiles[row..row + width] {
                if let Some(index) = tile_atlas_index(kind) {
                    counts[index as usize] += 1;
                }
            }
        }
        let height = if let Some(height) = height_uniform {
            height
        } else {
            let Heightmap::Full(height_tiles) = &chunk.heights else {
                unreachable!("heightmap is Full when not uniform");
            };
            let mut sum = 0_u32;
            for y in 0..width {
                let row = (local_y + y) * CHUNK_SIZE + local_x;
                for &value in &height_tiles[row..row + width] {
                    sum += u32::from(value);
                }
            }
            (sum / (width * width) as u32) as u8
        };
        return (dominant_atlas_index(counts), height);
    }

    // Крупная ячейка (LOD 3+) пересекает чанки: идём по чанкам и читаем слои напрямую.
    counts.fill(0);
    let mut sum = 0_u32;
    let mut count = 0_u32;
    let x_start = x0.max(0);
    let y_start = y0.max(0);
    let x_end = (x0 + cell).min(world_tiles);
    let y_end = (y0 + cell).min(world_tiles);
    let chunk_size = CHUNK_SIZE as u32;
    let mut y = y_start;
    while y < y_end {
        let wy = y as u32;
        let chunk_y = wy / chunk_size;
        let y_stop = y_end.min((chunk_y as i32 + 1) * chunk_side);
        let mut x = x_start;
        while x < x_end {
            let wx = x as u32;
            let chunk_x = wx / chunk_size;
            let x_stop = x_end.min((chunk_x as i32 + 1) * chunk_side);
            let chunk = world.chunk(ChunkPos {
                x: chunk_x,  y: chunk_y,
            });
            let local_x = (wx % chunk_size) as usize;
            let local_y = (wy % chunk_size) as usize;
            let width = (x_stop - x) as usize;
            let height = (y_stop - y) as usize;
            let area = (width * height) as u32;
            let terrain_uniform = match &chunk.terrain {
                TerrainTiles::Uniform(kind) => Some(*kind),
                TerrainTiles::Full(_) => None,
            };
            let height_uniform = chunk.heights.uniform_value();
            // Однородный вид/высоты чанка умножаются на площадь сразу.
            if let Some(kind) = terrain_uniform && let Some(index) = tile_atlas_index(kind) {
                counts[index as usize] += area;
            }
            if let Some(height) = height_uniform {
                sum += u32::from(height) * area;
            }
            if terrain_uniform.is_none() || height_uniform.is_none() {
                // Срезы `Full`-слоёв — без match и проверки индекса на каждый тайл.
                let kinds = match &chunk.terrain {
                    TerrainTiles::Full(tiles) => Some(&tiles[..]),
                    TerrainTiles::Uniform(_) => None,
                };
                let heights = match &chunk.heights {
                    Heightmap::Full(tiles) => Some(&tiles[..]),
                    Heightmap::Uniform(_) => None,
                };
                for row in 0..height {
                    let base = (local_y + row) * CHUNK_SIZE + local_x;
                    let end = base + width;
                    if let Some(kinds) = kinds {
                        for &kind in &kinds[base..end] {
                            if let Some(index) = tile_atlas_index(kind) {
                                counts[index as usize] += 1;
                            }
                        }
                    }
                    if let Some(heights) = heights {
                        for &value in &heights[base..end] {
                            sum += u32::from(value);
                        }
                    }
                }
            }
            count += area;
            x = x_stop;
        }
        y = y_stop;
    }
    let index = dominant_atlas_index(counts);
    let height = sum
        .checked_div(count)
        .map(|average| average as u8)
        .unwrap_or(crate::simulation::SEA_LEVEL);
    (index, height)
}

/// Выбирает самый частый индекс тайла; при равенстве — меньший индекс.
pub(crate) fn dominant_atlas_index(counts: &[u32]) -> Option<u8> {
    let mut best: Option<(u8, u32)> = None;
    for (index, &count) in counts.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let better = match best {
            None => true,
            Some((_, best_count)) => count > best_count,
        };
        if better {
            best = Some((index as u8, count));
        }
    }
    best.map(|(index, _)| index)
}

/// Индекс тайла в атласе; `Empty` не рисуется.
pub(crate) fn tile_atlas_index(kind: TileType) -> Option<u8> {
    match kind {
        TileType::Empty => None,
        other => Some(other as u8 - 1),
    }
}

#[cfg(test)]
mod visible_cull_tests {
    use super::*;

    /// Ранний выход «участок целиком в виде» не должен менять набор
    /// видимых блоков по сравнению с проверкой каждого листа.
    #[test]
    fn fully_inside_shortcut_matches_leaf_culling() {
        let world_tiles = 1024;
        let step = 16;
        let blocks_per_side = blocks_per_side(world_tiles, step);
        let target = Vec3::new(
            512.0 * WORLD_TILE_SIZE,
            512.0 * WORLD_TILE_SIZE,
            100.0,
        );
        let offsets = [
            Vec3::new(5_000.0, 0.0, 5_000.0),
            Vec3::new(20_000.0, 20_000.0, 20_000.0),
            Vec3::new(40_000.0, -2_000.0, 500.0),
        ];

        for offset in offsets {
            let transform =
                Transform::from_translation(target + offset).looking_at(target, Vec3::Z);
            // Малый вид — только пересечения; крупный — участок целиком в
            // кадре, то есть ранний выход по `fully_inside`.
            for half_view in [Vec2::new(1600.0, 900.0), Vec2::splat(50_000.0)] {
                let cull = ViewCull::new(
                    &transform,
                    half_view,
                    160.0,
                    0.0,
                    100_000.0,
                    world_tiles,
                    step,
                );

                let mut fast = Vec::new();
                cull.collect(
                    0,
                    0,
                    blocks_per_side,
                    blocks_per_side,
                    &mut fast,
                );

                let mut slow = Vec::new();
                for by in 0..blocks_per_side {
                    for bx in 0..blocks_per_side {
                        if cull.region(bx, by, bx + 1, by + 1).0 {
                            slow.push(BlockPos { x: bx, y: by });
                        }
                    }
                }

                fast.sort_by_key(|block| (block.x, block.y));
                slow.sort_by_key(|block| (block.x, block.y));
                assert_eq!(
                    fast, slow,
                    "набор видимых блоков разошёлся: {offset}, {half_view}"
                );
            }
        }
    }
}
