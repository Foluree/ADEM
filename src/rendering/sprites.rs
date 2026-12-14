//! Спрайты мира: объекты/постройки/культуры/предметы на тайлах — декор
//! terrain-блоков, запекаемый в 1–2 меша на блок (их спавнит `terrain.rs`
//! при постройке блока), дроп-сущности и существа — самостоятельные
//! camera-facing квады, контуры выделения, вспышки урона и счётчики
//! предметов. Общие ассеты (квад, материалы, контуры) кэшируются в
//! `WorldSpriteAssets`.

use bevy::platform::collections::HashMap;

use bevy::asset::RenderAssetUsages;
use bevy::image::ImageSampler;
use bevy::mesh::{Indices, PrimitiveTopology};
use bevy::prelude::*;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};

use crate::app::state::{EditorSelection, GameMode, GameState, TickAccumulator, interpolate_pos};
use crate::simulation::{BuildingKind, ChunkPos, EntityKind, Facing, ObjectKind, TilePos, World, CHUNK_SIZE, TILE_SIZE};

use super::isometric::{MAX_WORLD_HEIGHT, WORLD_TILE_SIZE, height_to_world, world_position};
use super::terrain::{BlockPos, lod_for_scale};
use super::textures::{AtlasKind, AtlasTexture, TextureAtlases};

/// Метка динамического спрайта существа (животного, человека).
#[derive(Component)]
pub(crate) struct EntitySprite;

/// Метка счётчика количества у лежащего предмета. Видимость пересчитывается
/// каждый кадр по зуму: на крупном LOD текста нет, а внутри LOD 0 он
/// скрывается, когда становится мельче `ITEM_COUNT_MIN_SCREEN_PX`.
#[derive(Component)]
pub(crate) struct ItemCountLabel;

/// Состояние спрайта одного видимого существа. Все поля живут и умирают
/// вместе: одна запись вместо согласованных `map`/`textures`/`transforms`
/// и отдельных карт `HurtFlashes` избавляет от шести хэш-поисков на
/// существо за кадр и держит данные рядом в памяти.
struct SpriteState {
    /// Bevy-сущность спрайта.
    entity: Entity,
    /// Текстура текущего материала: меняется только со сменой состояния/
    /// кадра анимации, поэтому `MeshMaterial3d` пере-инсертится лишь тогда.
    texture: AtlasTexture,
    /// Последний применённый к Bevy-сущности трансформ: стоящие/лежащие
    /// существа не двигаются, и переинсёрт `Transform` каждый кадр — лишняя
    /// работа для тысяч статичных спрайтов (и лишние change-detection лучи).
    transform: Transform,
    /// HP на прошлом кадре — для детекта удара.
    prev_hp: f32,
    /// Остаток подсветки урона; `<= 0.0` — вспышки нет.
    hurt_timer: f32,
    /// Overlay-спрайт «краснее» поверх основной текстуры.
    overlay: Option<Entity>,
    /// Существо было видно в текущем кадре (сбрасывается в `retain`).
    seen: bool,
}

/// Соответствие «id существа симуляции → состояние его спрайта».
/// Спрайты создаются только для видимых существ и удаляются, когда
/// существо уходит с экрана.
#[derive(Resource, Default)]
pub(crate) struct EntitySprites {
    map: HashMap<u64, SpriteState>,
}

/// Состояние спрайта одной item-сущности дропа: сама Bevy-сущность,
/// последняя позиция (тайл-координаты) для детекта движения и флаг
/// «предмет виден в текущем кадре». Одна запись вместо `map` + `HashSet`
/// видимых id + `Vec` stale и двух проходов по предметам.
struct ItemSpriteState {
    entity: Entity,
    last_pos: [f32; 2],
    seen: bool,
}

/// Соответствие «id item-сущности дропа → состояние её спрайта».
/// Лежащий дроп статичен, брошенный летит — позиция спрайта обновляется
/// при изменении координат сущности.
#[derive(Resource, Default)]
pub(crate) struct ItemEntitySprites {
    map: HashMap<u64, ItemSpriteState>,
}

/// Общий quad и материалы для world-space спрайтов с depth test.
/// `object_sizes` кэширует размеры спрайтов по текстуре: чтение размеров
/// из `Assets<Image>` на каждый спавн заменяется lookup'ом. Кэшируется
/// только загруженное изображение — до загрузки размер считается заново.
#[derive(Resource, Default)]
pub(crate) struct WorldSpriteAssets {
    /// Единичный квад для контуров (у контура своя текстура-канвас).
    quad: Option<Handle<Mesh>>,
    /// Меши спрайтов с запечёнными UV ячейки атласа. Разные меши с одним
    /// материалом Bevy может рисовать одним batch set (multi-draw).
    meshes: HashMap<AtlasTexture, Handle<Mesh>>,
    /// Общие материалы на атлас: UV уже в мешах, поэтому материал не
    /// зависит от конкретной текстуры. `bool` — красная подсветка урона.
    materials: HashMap<(AtlasKind, bool), Handle<StandardMaterial>>,
    /// Кэш контуров выделения: материал + пад-факторы квада по исходной
    /// текстуре (одна запись вместо двух согласованных кэшей).
    pub(crate) outlines: HashMap<AtlasTexture, OutlineAsset>,
    /// Кэш материалов голограммы: (атлас, зелёная/красная сторона).
    pub(crate) hologram_materials: HashMap<(AtlasKind, bool), Handle<StandardMaterial>>,
    /// Размеры спрайтов объектов по размеру исходной текстуры: при массовой
    /// пересборке LOD-0 блоков одна и та же текстура масштабируется тысячи
    /// раз, пересчёт на каждый объект лишний.
    object_sizes: HashMap<UVec2, Vec2>,
    /// Смещения декора в плоскости земли по повороту камеры: поворот
    /// фиксирован, но вызовы `ground_screen_vertical_offset` шли на каждый
    /// объект и предмет каждого блока.
    ground_offsets: HashMap<[u32; 4], DecorOffsets>,
    /// Горизонтальное смещение тряски деревьев по тайлу (мировые единицы).
    /// Заполняется из `World::tree_chops` на кадре, поэтому пересборка
    /// декора не трогает симуляцию.
    tree_shake: HashMap<TilePos, Vec3>,
    /// Смещения прошлого вызова: сравнение с новыми даёт только реально
    /// изменившиеся тайлы. Карта переиспользуется через `swap` с
    /// `tree_shake`, поэтому аллокации между кадрами не теряются.
    tree_shake_prev: HashMap<TilePos, Vec3>,
    /// Тайлы, где смещение тряски изменилось в текущем кадре, — рендер
    /// пересобирает их декор. Вектор переиспользуется между кадрами.
    tree_shake_dirty: Vec<TilePos>,
}

/// Предвычисленные при данном повороте камеры величины декора.
#[derive(Clone, Copy)]
pub(crate) struct DecorOffsets {
    /// Верх камеры в мире (направление «вверх по экрану»).
    pub(crate) camera_up: Vec3,
    /// Сдвиг объекта вниз по экрану в плоскости земли.
    pub(crate) object_drop: Vec3,
    /// Полное смещение предмета на земле: высота + экранный сдвиг.
    pub(crate) item_offset: Vec3,
}

impl WorldSpriteAssets {
    /// Смещения декора для поворота камеры (кэш по битам кватерниона).
    pub(crate) fn decor_offsets(&mut self, camera_rotation: Quat) -> DecorOffsets {
        let key = camera_rotation.to_array().map(f32::to_bits);
        if let Some(offsets) = self.ground_offsets.get(&key) {
            return *offsets;
        }
        let camera_up = camera_rotation * Vec3::Y;
        let offsets = DecorOffsets {
            camera_up,
            object_drop: ground_screen_vertical_offset(
                camera_rotation,
                -OBJECT_SPRITE_SCREEN_DROP_PX,
            ),
            item_offset: camera_up * (TILE_SIZE * 0.3)
                + ground_screen_vertical_offset(camera_rotation, GROUND_ITEM_SCREEN_OFFSET),
        };
        self.ground_offsets.insert(key, offsets);
        offsets
    }

    /// Размер спрайта объекта по размерам исходной текстуры (кэш).
    pub(crate) fn object_size(&mut self, texture_size: UVec2) -> Vec2 {
        *self
            .object_sizes
            .entry(texture_size)
            .or_insert_with(|| object_sprite_size(texture_size))
    }

    /// Текущее смещение тряски дерева на тайле (ноль — не трясётся).
    pub(crate) fn tree_shake(&self, pos: TilePos) -> Vec3 {
        self.tree_shake.get(&pos).copied().unwrap_or(Vec3::ZERO)
    }

    /// Пересчитывает тряску деревьев по прогрессу рубки (`World::tree_chops`)
    /// и копит тайлы, чьё смещение изменилось, в `tree_shake_dirty`.
    /// `false` — тряски нет и не было: декор пересобирать не нужно.
    /// Смещение — затухающая синусоида по экранной горизонтали, два
    /// колебания за `TREE_SHAKE_TICKS`.
    pub(crate) fn update_tree_shakes(
        &mut self,
        world: &World,
        tick: u64,
        camera_rotation: Quat,
    ) -> bool {
        self.tree_shake_dirty.clear();
        if self.tree_shake.is_empty() && world.tree_chops.is_empty() {
            return false;
        }
        // `tree_shake` становится картой прошлого кадра, а аллокация
        // прошлого кадра — новой картой: обе переиспользуются.
        std::mem::swap(&mut self.tree_shake, &mut self.tree_shake_prev);
        self.tree_shake.clear();
        let right = camera_rotation * Vec3::X;
        for (&pos, chop) in &world.tree_chops {
            let age = tick.saturating_sub(chop.last_tick);
            if age >= TREE_SHAKE_TICKS {
                continue;
            }
            let t = age as f32 / TREE_SHAKE_TICKS as f32;
            let wobble = (t * std::f32::consts::TAU * 2.0).sin() * (1.0 - t);
            let offset = right * (TREE_SHAKE_PX * wobble);
            // Смещение считается из тика детерминированно: равное значение
            // не меняет геометрию, и блок пересобирать незачем.
            if self.tree_shake_prev.get(&pos) != Some(&offset) {
                self.tree_shake_dirty.push(pos);
            }
            self.tree_shake.insert(pos, offset);
        }
        // Тайлы, переставшие трястись, нужно вернуть в ноль.
        for pos in self.tree_shake_prev.keys() {
            if !self.tree_shake.contains_key(pos) {
                self.tree_shake_dirty.push(*pos);
            }
        }
        !self.tree_shake_dirty.is_empty()
    }

    /// Тайлы, у которых тряска изменилась в этом кадре.
    pub(crate) fn shaken_tiles(&self) -> &[TilePos] {
        &self.tree_shake_dirty
    }
}

/// Контур выделения для одной текстуры: материал белого дилатированного
/// силуэта и пад-факторы квада — во сколько раз канвас контура шире/выше
/// исходной текстуры. Внутренняя область канваса при таком масштабе ложится
/// на спрайт один в один, кольцо выходит ровно на радиус дилатации.
#[derive(Clone)]
pub(crate) struct OutlineAsset {
    pub(crate) material: Handle<StandardMaterial>,
    pub(crate) pad: Vec2,
}

/// Сколько секунд после удара существо подсвечивается красным.
const HURT_FLASH_SECS: f32 = 0.33;
/// Подсветка урона: красный поверх текстуры с 60% альфы.
const HURT_TINT: Color = Color::srgba(1.0, 0.0, 0.0, 0.6);

/// Длительность и амплитуда тряски дерева после удара топором, в тиках
/// и мировых единицах. Смещение — по экранной горизонтали (камера
/// зафиксирована, поворот — фиксированный изометрический ракурс).
const TREE_SHAKE_TICKS: u64 = 8;
const TREE_SHAKE_PX: f32 = 2.5;

/// Состояние контура одного существа: Bevy-сущность квадрата, текстура,
/// из которой собран материал силуэта, и последний применённый трансформ.
struct OutlineState {
    entity: Entity,
    /// Смена состояния/кадра анимации меняет текстуру спрайта — без
    /// трекинга силуэт оставался бы от прежнего состояния и
    /// рассинхронизировался с целью.
    texture: AtlasTexture,
    /// Последний записанный в Bevy трансформ: статичные существа не
    /// должны каждый кадр помечать `Transform` изменённым.
    transform: Transform,
}

/// Контур выделения существа в редакторе (белая рамка): соответствие
/// «id существа → состояние квадрата-контура». Контуры живут, пока
/// сущность подсвечена (`EditorSelection`) и видна.
#[derive(Resource, Default)]
pub(crate) struct SelectionOutlines {
    map: HashMap<u64, OutlineState>,
}

/// Толщина белого контура выделения в мировых пикселях (с каждой стороны).
/// Одна для всех существ: кольцо одинаково выглядит на одном зуме независимо
/// от плотности пикселей текстуры.
pub(crate) const OUTLINE_THICKNESS_PX: f32 = 0.33;

/// Размер спрайта волка в пикселях мира. Текстура 128×128, но рисунок
/// занимает её центр (тело — около 1/3 кадра), поэтому два тайла дают
/// зверя длиной примерно в тайл, сопоставимо с игроком.
pub(crate) const WOLF_SPRITE_PX: f32 = TILE_SIZE * 2.0;

/// Размер спрайта кролика в пикселях мира. Текстура 128×128, но рисунок
/// заметно меньше волчьего (~25×24 px): при кваде в два тайла кролик
/// выглядит примерно вдвое уже волка.
pub(crate) const RABBIT_SPRITE_PX: f32 = TILE_SIZE * 2.0;

/// Размер спрайта игрока в пикселях мира (текстура 256×256 масштабируется
/// до тайла; объекты масштабируются отдельно — см. `object_sprite_size`).
const PLAYER_SPRITE_PX: f32 = TILE_SIZE;

/// Наземные предметы рисуются заметно меньше существ и ниже относительно
/// проекции тайла, ближе к его экранному центру.
const GROUND_ITEM_SCALE: f32 = 0.75;
const GROUND_ITEM_SCREEN_OFFSET: f32 = -TILE_SIZE * 0.25;

/// На сколько мировых пикселей сдвигать плоские спрайты объектов и
/// построек вниз **по экрану**. Сдвиг выполняется в плоскости земли
/// (см. `ground_screen_vertical_offset`), поэтому высота спрайта не
/// меняется и он не врастает в рельеф.
pub(crate) const OBJECT_SPRITE_SCREEN_DROP_PX: f32 = 8.0;

pub(crate) fn ground_screen_vertical_offset(camera_rotation: Quat, pixels: f32) -> Vec3 {
    let camera_up = camera_rotation * Vec3::Y;
    let ground_up = camera_up.truncate();
    let projected_length = ground_up.length_squared();
    if projected_length <= f32::EPSILON {
        return Vec3::ZERO;
    }
    Vec3::new(ground_up.x, ground_up.y, 0.0) * (pixels / projected_length)
}

/// Непрозрачная область рисунка в текстуре, в долях ширины/высоты
/// (правая и нижняя границы — исключающие). Считается по альфа-каналу
/// один раз на текстуру; из неё выводятся «ноги на землю», зона пикинга
/// курсором и радиус дилатации контура выделения — ручные константы
/// протухали при каждой перерисовке спрайтов.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SpriteAlphaBounds {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl SpriteAlphaBounds {
    /// Сдвиг спрайта вниз, в долях высоты, чтобы нижние пиксели рисунка
    /// стояли на земле: доля прозрачной полосы под рисунком.
    pub fn bottom_offset(self) -> f32 {
        1.0 - self.bottom
    }
}

/// Кэш видимых областей спрайтов существ по альфа-каналу их текстур.
/// Заполняется по мере загрузки ассетов (`update_entity_sprite_visuals`);
/// рендер и пикинг обязаны видеть один и тот же рисунок, поэтому источник
/// один — фактические пиксели текстуры.
#[derive(Resource, Default)]
pub(crate) struct EntitySpriteVisuals {
    map: HashMap<AtlasTexture, Option<SpriteAlphaBounds>>,
    /// Все текстуры существ отсканированы — дальше система бесплатна.
    warm: bool,
}

impl EntitySpriteVisuals {
    /// Границы рисунка текстуры. `None` — текстура ещё не отсканирована
    /// или непрозрачных пикселей в ней нет.
    pub(crate) fn bounds(&self, texture: AtlasTexture) -> Option<SpriteAlphaBounds> {
        self.map.get(&texture).copied().flatten()
    }

    /// Сдвиг «ног на землю» для текстуры; 0.0, пока границы неизвестны.
    pub(crate) fn bottom_offset(&self, texture: AtlasTexture) -> f32 {
        self.bounds(texture).map_or(0.0, SpriteAlphaBounds::bottom_offset)
    }
}

/// Непрозрачные границы рисунка по альфа-каналу (порог 128 — тот же, что
/// у контура выделения). `None` — формат не RGBA8 или рисунка нет.
pub(crate) fn scan_alpha_bounds(image: &Image) -> Option<SpriteAlphaBounds> {
    if image.texture_descriptor.format != TextureFormat::Rgba8UnormSrgb {
        return None;
    }
    let width = image.width();
    let height = image.height();
    if width == 0 || height == 0 {
        return None;
    }
    let pixels = image.data.as_deref()?;
    // Уровень 0: у изображения с мипами `data` длиннее и содержит цепочку
    // уровней, границы считаются только по основному.
    let level_len = width as usize * height as usize * 4;
    if pixels.len() < level_len {
        return None;
    }
    let pixels = &pixels[..level_len];
    let row_len = width as usize * 4;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (u32::MAX, u32::MAX, 0, 0);
    // Построчный обход вместо `index % width` и `index / width` на каждый
    // непрозрачный пиксель: границы строки даёт `position`/`rposition`,
    // экстремумы по X обновляются один раз на строку.
    for (y, row) in pixels.chunks_exact(row_len).enumerate() {
        let row = row.as_chunks::<4>().0;
        let Some(first) = row.iter().position(|pixel| pixel[3] >= 128) else {
            continue;
        };
        let last = row
            .iter()
            .rposition(|pixel| pixel[3] >= 128)
            .unwrap_or(first);
        min_x = min_x.min(first as u32);
        max_x = max_x.max(last as u32);
        min_y = min_y.min(y as u32);
        max_y = max_y.max(y as u32);
    }
    (max_x >= min_x).then(|| SpriteAlphaBounds {
        left: min_x as f32 / width as f32,
        top: min_y as f32 / height as f32,
        right: (max_x + 1) as f32 / width as f32,
        bottom: (max_y + 1) as f32 / height as f32,
    })
}

/// Скан видимых областей текстур существ: кэш наполняется по мере загрузки
/// ассетов, после полного прогрева система сводится к раннему выходу.
/// Хэндлы текстур известны на старте, ассеты грузятся асинхронно — недостающие
/// досканиваются на следующих кадрах.
pub(crate) fn update_entity_sprite_visuals(
    atlases: Option<Res<TextureAtlases>>,
    images: Res<Assets<Image>>,
    mut visuals: ResMut<EntitySpriteVisuals>,
) {
    if visuals.warm {
        return;
    }
    let Some(atlases) = atlases else {
        return;
    };
    let mut scanned = 0;
    let mut total = 0;
    for &texture in atlases.entity_textures() {
        total += 1;
        if visuals.map.contains_key(&texture) {
            scanned += 1;
            continue;
        }
        if let Some(image) = images.get(atlases.source(texture)) {
            visuals.map.insert(texture, scan_alpha_bounds(image));
            scanned += 1;
        }
    }
    visuals.warm = scanned == total;
}

/// Кегль счётчика лежащих предметов и его масштаб. Растр крупный
/// (40 px × 0.1): при мелком кегле глифы состоят из нескольких пикселей
/// и выглядят мылом при любом зуме.
const ITEM_COUNT_FONT_SIZE: f32 = 40.0;
const ITEM_COUNT_SCALE: f32 = 0.1;

/// Номинальная высота счётчика в пикселях мира.
const ITEM_COUNT_WORLD_PX: f32 = ITEM_COUNT_FONT_SIZE * ITEM_COUNT_SCALE;

/// Минимальный размер счётчика на экране, px. Мельче — это уже мыльный
/// пиксель, текст не показывается (и не спавнится на крупных LOD).
const ITEM_COUNT_MIN_SCREEN_PX: f32 = 4.0;

pub(crate) fn world_sprite_quad(
    meshes: &mut Assets<Mesh>,
    sprite_assets: &mut WorldSpriteAssets,
) -> Handle<Mesh> {
    sprite_assets
        .quad
        .get_or_insert_with(|| meshes.add(unit_quad_mesh()))
        .clone()
}

/// Единичный квад в том же формате вершин, что и батчи декора: только
/// POSITION + UV_0. `Rectangle` добавляет ещё и нормали, из-за чего меши
/// попадают в другой вариант пайплайна и слэб аллокатора.
fn unit_quad_mesh() -> Mesh {
    let mut batch = QuadBatch::default();
    batch.push([0.0, 0.0, 1.0, 1.0], &Transform::IDENTITY);
    batch.into_mesh().expect("квад всегда непустой")
}

/// Меш спрайта с UV, запечёнными в ячейку атласа. Один материал на атлас
/// (см. `world_sprite_material`) тогда подходит всем его текстурам, а
/// разные меши Bevy может собрать в один multi-draw batch set.
pub(crate) fn sprite_mesh(
    atlases: &TextureAtlases,
    texture: AtlasTexture,
    meshes: &mut Assets<Mesh>,
    sprite_assets: &mut WorldSpriteAssets,
) -> Handle<Mesh> {
    sprite_assets
        .meshes
        .entry(texture)
        .or_insert_with(|| {
            let [u0, v0, u1, v1] = atlases.uv(texture);
            let mut batch = QuadBatch::default();
            batch.push([u0, v0, u1, v1], &Transform::IDENTITY);
            meshes.add(batch.into_mesh().expect("квад всегда непустой"))
        })
        .clone()
}

/// Материал контура выделения для текстуры: белый силуэт, дилатированный
/// на радиус, соответствующий `OUTLINE_THICKNESS_PX` при данном размере
/// спрайта. `None` — текстура ещё не загружена (контур появится на кадре
/// после загрузки; система вызывается на каждый кадр выделения).
fn world_outline_asset(
    images: &mut Assets<Image>,
    atlases: &TextureAtlases,
    texture: AtlasTexture,
    sprite_size: Vec2,
    sprite_assets: &mut WorldSpriteAssets,
    materials: &mut Assets<StandardMaterial>,
) -> Option<OutlineAsset> {
    if let Some(asset) = sprite_assets.outlines.get(&texture) {
        return Some(asset.clone());
    }
    // Размеры и канвас извлекаются до вставки новой текстуры: мутация
    // `Assets<Image>` несовместима с живым заёмом источника.
    let (width, height, radius_x, radius_y, image) = {
        let source = images.get(atlases.source(texture))?;
        let radius_x = outline_radius_texels(source.width(), sprite_size.x);
        let radius_y = outline_radius_texels(source.height(), sprite_size.y);
        let image = build_outline_image(source, radius_x, radius_y)?;
        (source.width(), source.height(), radius_x, radius_y, image)
    };
    let asset = OutlineAsset {
        material: materials.add(StandardMaterial {
            base_color: Color::WHITE,
            base_color_texture: Some(images.add(image)),
            alpha_mode: AlphaMode::Mask(0.5),
            cull_mode: None,
            unlit: true,
            ..default()
        }),
        pad: Vec2::new(
            (width + 2 * radius_x) as f32 / width as f32,
            (height + 2 * radius_y) as f32 / height as f32,
        ),
    };
    sprite_assets.outlines.insert(texture, asset.clone());
    Some(asset)
}

/// Радиус дилатации в текселях, дающий `OUTLINE_THICKNESS_PX` мировых
/// пикселей. Плотность пикселей у текстур разная (человек — 256 текселей
/// на 16 мировых, волк — 128 на 32), радиус её компенсирует.
pub(crate) fn outline_radius_texels(texture_px: u32, sprite_world_px: f32) -> u32 {
    (OUTLINE_THICKNESS_PX * texture_px as f32 / sprite_world_px)
        .round()
        .max(1.0) as u32
}

/// Белый силуэт рисунка, дилатированный на заданный радиус: канвас на
/// 2·radius шире и выше исходника, непрозрачные пиксели — белые. Контур
/// рисуется этим канвасом с трансформом спрайта (масштаб — на канвасные
/// доли, см. `OutlineAsset::pad`), поэтому кольцо везде одной толщины
/// и не зависит от того, где в текстуре лежит рисунок. `None` — формат
/// не RGBA8 или рисунка нет (строить контур не из чего).
pub(crate) fn build_outline_image(source: &Image, radius_x: u32, radius_y: u32) -> Option<Image> {
    if source.texture_descriptor.format != TextureFormat::Rgba8UnormSrgb {
        return None;
    }
    let pixels = source.data.as_deref()?;
    let width = source.width();
    let height = source.height();
    if width == 0 || height == 0 {
        return None;
    }
    // Канвас строится по основному уровню; хвост мипов в `data` не трогаем.
    let level_len = width as usize * height as usize * 4;
    if pixels.len() < level_len {
        return None;
    }
    let pixels = &pixels[..level_len];
    let mask: Vec<bool> = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| pixel[3] >= 128)
        .collect();
    let dilated = dilate_mask(&mask, width, height, radius_x, radius_y);

    let canvas_width = width + 2 * radius_x;
    let canvas_height = height + 2 * radius_y;
    let mut data = vec![0_u8; (canvas_width * canvas_height * 4) as usize];
    // Построчная запись канваса: без `% width`/`/ width` на каждый
    // закрашенный пиксель и с последовательным доступом к памяти.
    let row_len = width as usize;
    let canvas_row_len = canvas_width as usize * 4;
    for (y, source_row) in dilated.chunks_exact(row_len).enumerate() {
        let start = (y + radius_y as usize) * canvas_row_len + radius_x as usize * 4;
        let dst = &mut data[start..start + row_len * 4];
        let (pixels, _) = dst.as_chunks_mut::<4>();
        for (pixel, &set) in pixels.iter_mut().zip(source_row) {
            if set {
                *pixel = [255, 255, 255, 255];
            }
        }
    }
    let mut outline = Image::new(
        Extent3d {
            width: canvas_width,
            height: canvas_height,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        data,
        TextureFormat::Rgba8UnormSrgb,
        // Канвас нужен только GPU: `default()` держал бы копию пикселей
        // в основной мир-памяти до конца жизни ассета.
        RenderAssetUsages::RENDER_WORLD,
    );
    // Рисунок пиксель-арта: жёсткие края кольца без размытия.
    outline.sampler = ImageSampler::nearest();
    Some(outline)
}

/// Дилатация бинарной маски прямоугольником (2·radius+1)², сепарабельно:
/// горизонтальный и вертикальный проходы со скользящим окном пересчёта
/// счётчика — O(W·H) независимо от радиуса. Углы кольца прямые; для
/// контура в несколько мировых пикселей это неотличимо от круга.
pub(crate) fn dilate_mask(mask: &[bool], width: u32, height: u32, radius_x: u32, radius_y: u32) -> Vec<bool> {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let rx = radius_x as usize;
    let ry = radius_y as usize;

    // Горизонтальный проход: окно [x - rx, x + rx] по строке, счётчик
    // непрозрачных пикселей в нём обновляется инкрементально.
    let mut horizontal = vec![false; mask.len()];
    for y in 0..height {
        let row = y * width;
        let mut count = mask[row..row + rx.min(width - 1) + 1]
            .iter()
            .filter(|pixel| **pixel)
            .count();
        for x in 0..width {
            horizontal[row + x] = count > 0;
            if x >= rx && mask[row + x - rx] {
                count -= 1;
            }
            let added = x + rx + 1;
            if added < width && mask[row + added] {
                count += 1;
            }
        }
    }

    // Вертикальный проход: счётчики по столбцам, обход построчный.
    // Идём по памяти последовательно (старый обход по столбцам прыгал
    // через `width` байт и не векторизовался), семантика та же.
    let mut dilated = vec![false; mask.len()];
    let mut counts = vec![0_u32; width];
    for row in 0..=ry.min(height - 1) {
        let row = &horizontal[row * width..][..width];
        for (count, &opaque) in counts.iter_mut().zip(row) {
            *count += opaque as u32;
        }
    }
    for y in 0..height {
        let row = y * width;
        for (pixel, &count) in dilated[row..][..width].iter_mut().zip(&counts) {
            *pixel = count > 0;
        }
        if y >= ry {
            let row = &horizontal[(y - ry) * width..][..width];
            for (count, &opaque) in counts.iter_mut().zip(row) {
                *count -= opaque as u32;
            }
        }
        let added = y + ry + 1;
        if added < height {
            let row = &horizontal[added * width..][..width];
            for (count, &opaque) in counts.iter_mut().zip(row) {
                *count += opaque as u32;
            }
        }
    }
    dilated
}

/// Общий материал атласа: UV запечены в меши, поэтому от конкретной
/// текстуры зависит только вид атласа.
fn atlas_material(
    atlases: &TextureAtlases,
    kind: AtlasKind,
    hurt_tint: bool,
    sprite_assets: &mut WorldSpriteAssets,
    materials: &mut Assets<StandardMaterial>,
) -> Handle<StandardMaterial> {
    sprite_assets
        .materials
        .entry((kind, hurt_tint))
        .or_insert_with(|| {
            materials.add(StandardMaterial {
                base_color: if hurt_tint { HURT_TINT } else { Color::WHITE },
                base_color_texture: Some(atlases.atlas(kind).image.clone()),
                alpha_mode: if hurt_tint {
                    AlphaMode::Blend
                } else {
                    AlphaMode::Mask(0.5)
                },
                cull_mode: None,
                unlit: true,
                ..default()
            })
        })
        .clone()
}

fn world_sprite_material(
    atlases: &TextureAtlases,
    texture: AtlasTexture,
    hurt_tint: bool,
    sprite_assets: &mut WorldSpriteAssets,
    materials: &mut Assets<StandardMaterial>,
) -> Handle<StandardMaterial> {
    // UV запечены в меш, поэтому материал общий на весь атлас: меньше
    // бинд-групп и больше возможностей для batching.
    atlas_material(atlases, texture.kind, hurt_tint, sprite_assets, materials)
}

/// Консервативный отсекатель спрайтов в плоскости земли: две линейные
/// проекции на экранные оси камеры вместо матричного `world_to_viewport`
/// и поиска чанка ради высоты на каждую сущность. Точная проверка
/// viewport'а остаётся второй ступенью, поэтому отсекатель обязан быть
/// шире экрана: учитывает размер спрайта, наклон камеры (по вертикали
/// экрана земля растянута) и разброс высот рельефа.
pub(crate) struct GroundCull {
    /// Положение камеры, спроецированное на плоскость земли (мировые px).
    origin: Vec2,
    /// Экранная горизонталь/вертикаль в координатах плоскости земли.
    right: Vec2,
    up: Vec2,
    right_limit: f32,
    up_min: f32,
    up_max: f32,
}

impl GroundCull {
    pub(crate) fn new(
        camera_transform: &Transform,
        ortho: &OrthographicProjection,
        viewport: Vec2,
        margin_world_px: f32,
    ) -> Self {
        let rotation = camera_transform.rotation;
        let right = (rotation * Vec3::X).truncate();
        let up = (rotation * Vec3::Y).truncate();
        let up_axis = rotation * Vec3::Y;
        let half = viewport * (ortho.scale * 0.5);
        let margin = margin_world_px;
        // Вклад высоты рельефа (0..MAX_WORLD_HEIGHT) в экранную вертикаль:
        // точки на разной высоте проецируются в разные строки.
        let z_low = up_axis.z * (0.0 - camera_transform.translation.z);
        let z_high = up_axis.z * (MAX_WORLD_HEIGHT - camera_transform.translation.z);
        let (z_low, z_high) = if z_low <= z_high {
            (z_low, z_high)
        } else {
            (z_high, z_low)
        };
        // `right.z` у изометрической камеры нулевой, но запас на всякий
        // случай оставляем: отсекатель не должен резать видимое.
        let right_limit = half.x + margin + (rotation * Vec3::X).z.abs() * MAX_WORLD_HEIGHT;
        Self {
            origin: camera_transform.translation.truncate(),
            right,
            up,
            right_limit,
            up_min: -(half.y + margin) - z_high,
            up_max: (half.y + margin) - z_low,
        }
    }

    /// Может ли точка земли `ground` (мировые px) попасть на экран.
    #[inline]
    pub(crate) fn contains(&self, ground: Vec2) -> bool {
        let delta = ground - self.origin;
        let horizontal = self.right.dot(delta);
        if horizontal.abs() > self.right_limit {
            return false;
        }
        let vertical = self.up.dot(delta);
        vertical >= self.up_min && vertical <= self.up_max
    }
}

/// Синхронизирует спрайты item-сущностей дропа с `world.item_entities`:
/// новый дроп — спрайт, подбор/исчезновение — снятие спрайта. Лежащий
/// предмет статичен, брошенный летит — позиция спрайта обновляется при
/// изменении координат сущности.
pub(crate) fn update_item_entity_sprites(
    mut commands: Commands,
    state: Res<GameState>,
    atlases: Option<Res<TextureAtlases>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut sprite_assets: ResMut<WorldSpriteAssets>,
    mut sprites: ResMut<ItemEntitySprites>,
    camera: Query<(&Camera, &Transform, &Projection), (With<Camera2d>, Without<EntitySprite>)>,
    mut sprite_transforms: Query<&mut Transform, With<EntitySprite>>,
) {
    let Some(world) = state.world.as_ref() else {
        // Во время фонового сохранения мир временно в потоке: спрайты не
        // снимаем, они продолжают показывать замороженный кадр.
        if state.saving {
            return;
        }
        for (_, sprite) in sprites.map.drain() {
            commands.entity(sprite.entity).despawn();
        }
        return;
    };
    let Some(atlases) = atlases else {
        return;
    };
    let Ok((camera, camera_transform, projection)) = camera.single() else {
        return;
    };
    let Projection::Orthographic(ortho) = projection else {
        return;
    };
    let Some(viewport_size) = camera.logical_viewport_size() else {
        return;
    };
    let camera_global = GlobalTransform::from(*camera_transform);
    let margin_px = (TILE_SIZE * 2.0) / ortho.scale;
    // Спрайты создаются только для видимых предметов: дроп может лежать
    // в любом месте мира, и Bevy-сущность на каждый предмет не нужна.
    // Грубый отсекатель по плоскости земли снимает матрицу и поиск чанка
    // с подавляющего большинства предметов.
    let cull = GroundCull::new(camera_transform, ortho, viewport_size, margin_px);
    let camera_up = camera_transform.rotation * Vec3::Y;
    let height = TILE_SIZE * 0.3;
    // Один проход: отсекаем невидимые, обновляем существующие спрайты и
    // спавним новые. Отсечение и `world_position` считаются по разу.
    for entity in &world.item_entities.items {
        let ground = Vec2::new(entity.pos.x, entity.pos.y) * WORLD_TILE_SIZE;
        if !cull.contains(ground) {
            continue;
        }
        let item_world = world_position(world, Vec2::new(entity.pos.x, entity.pos.y));
        let Ok(viewport_pos) = camera.world_to_viewport(&camera_global, item_world) else {
            continue;
        };
        if viewport_pos.x < -margin_px
            || viewport_pos.x > viewport_size.x + margin_px
            || viewport_pos.y < -margin_px
            || viewport_pos.y > viewport_size.y + margin_px
        {
            continue;
        }
        let pos_xy = [entity.pos.x, entity.pos.y];
        if let Some(sprite) = sprites.map.get_mut(&entity.id) {
            sprite.seen = true;
            // Лежащий предмет не двигается; летящий — обновляем позицию
            // спрайта (интерполяция не нужна: шаг тика и так плавный).
            if (sprite.last_pos[0] - pos_xy[0]).abs() > 1e-4
            || (sprite.last_pos[1] - pos_xy[1]).abs() > 1e-4
            {
                if let Ok(mut transform) = sprite_transforms.get_mut(sprite.entity) {
                    transform.translation = item_world + camera_up * height;
                }
                sprite.last_pos = pos_xy;
            }
            continue;
        }
        let texture = atlases.item(entity.stack.kind);
        let mesh = sprite_mesh(&atlases, texture, &mut meshes, &mut sprite_assets);
        let material =
            world_sprite_material(&atlases, texture, false, &mut sprite_assets, &mut materials);
        let size = Vec2::splat(TILE_SIZE * 0.5 * GROUND_ITEM_SCALE);
        let mut transform = Transform::from_translation(item_world + camera_up * height)
            .with_rotation(camera_transform.rotation);
        transform.scale = Vec3::new(size.x, size.y, 1.0);
        let bevy_entity = commands
            .spawn((Mesh3d(mesh), MeshMaterial3d(material), transform, EntitySprite))
            .id();
        sprites.map.insert(
            entity.id,
            ItemSpriteState {
                entity: bevy_entity,
                last_pos: pos_xy,
                seen: true,
            },
        );
    }
    // Подобранные/исчезнувшие/ушедшие с экрана предметы снимаются в том же
    // кадре; `seen` сбрасывается у переживших кадр записей.
    sprites.map.retain(|_, sprite| {
        if std::mem::take(&mut sprite.seen) {
            return true;
        }
        commands.entity(sprite.entity).despawn();
        false
    });
}

/// Обновляет спрайты животных: создаёт их для видимых существ, двигает
/// интерполяцией между тиками, меняет текстуру по состоянию и кадру
/// анимации, зеркалит при взгляде влево. Невидимые существа не держат
/// Bevy-сущностей — рендер читает только видимую область.
pub(crate) fn update_entity_sprites(
    mut commands: Commands,
    state: Res<GameState>,
    acc: Res<TickAccumulator>,
    time: Res<Time>,
    atlases: Option<Res<TextureAtlases>>,
    visuals: Res<EntitySpriteVisuals>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut sprite_assets: ResMut<WorldSpriteAssets>,
    mut sprites: ResMut<EntitySprites>,
    camera: Query<(&Camera, &Transform, &Projection), With<Camera2d>>,
    mut transforms: Query<&mut Transform, Without<Camera2d>>,
    mut mesh_handles: Query<&mut Mesh3d>,
    mut material_handles: Query<&mut MeshMaterial3d<StandardMaterial>>,
) {
    let Some(world) = state.world.as_ref() else {
        if state.saving {
            return;
        }
        for (_, sprite) in sprites.map.drain() {
            commands.entity(sprite.entity).despawn();
            if let Some(overlay) = sprite.overlay {
                commands.entity(overlay).despawn();
            }
        }
        return;
    };
    let Some(atlases) = atlases else {
        return;
    };
    let Ok((camera, camera_transform, projection)) = camera.single() else {
        return;
    };
    let Projection::Orthographic(ortho) = projection else {
        return;
    };
    let Some(viewport_size) = camera.logical_viewport_size() else {
        return;
    };
    let sprite_margin_px = WOLF_SPRITE_PX / ortho.scale;
    let camera_global = GlobalTransform::from(*camera_transform);
    let camera_up = camera_transform.rotation * Vec3::Y;

    // Таймеры вспышек урона гаснут по реальному времени.
    let delta = time.delta_secs();

    let cull = GroundCull::new(camera_transform, ortho, viewport_size, sprite_margin_px);
    for entity in world.entities.iter() {
        // Человек в шалаше визуально «ушёл внутрь»: Bevy-сущность 
        // спрайта не создаётся (и удаляется, если была).
        if entity.is_inside_hut(world) {
            continue;
        }
        let pos = interpolate_pos(entity.prev_pos, entity.pos, &acc);
        let ground = Vec2::new(pos.x, pos.y) * WORLD_TILE_SIZE;
        if !cull.contains(ground) {
            continue;
        }
        let world_pos = world_position(world, Vec2::new(pos.x, pos.y));
        let Ok(viewport_pos) = camera.world_to_viewport(&camera_global, world_pos) else {
            continue;
        };
        if viewport_pos.x < -sprite_margin_px
            || viewport_pos.x > viewport_size.x + sprite_margin_px
            || viewport_pos.y < -sprite_margin_px
            || viewport_pos.y > viewport_size.y + sprite_margin_px
        {
            continue;
        }

        let texture = atlases.entity(entity);
        let transform = entity_transform(
            world_pos,
            camera_transform.rotation,
            camera_up,
            entity_sprite_size(entity.kind),
            visuals.bottom_offset(texture),
            entity.facing == Facing::Left,
        );
        let Some(sprite) = sprites.map.get_mut(&entity.id) else {
            // Новое видимое существо: спрайт создаётся с текущими текстурой и трансформом.
            let mesh = sprite_mesh(&atlases, texture, &mut meshes, &mut sprite_assets);
            let material = world_sprite_material(
                &atlases,
                texture,
                false,
                &mut sprite_assets,
                &mut materials,
            );
            let bevy_entity = commands
                .spawn((
                    Mesh3d(mesh),
                    MeshMaterial3d(material),
                    transform,
                    EntitySprite,
                ))
                .id();
            sprites.map.insert(
                entity.id,
                SpriteState {
                    entity: bevy_entity,
                    texture,
                    transform,
                    prev_hp: entity.hp,
                    hurt_timer: 0.0,
                    overlay: None,
                    seen: true,
                },
            );
            continue;
        };

        sprite.seen = true;
        // Таймер гаснет до детекта удара — как прежний `retain` перед циклом.
        if sprite.hurt_timer > 0.0 {
            sprite.hurt_timer -= delta;
        }
        // Детект удара: HP стало меньше, чем на прошлом кадре — вспышка.
        if entity.hp < sprite.prev_hp {
            sprite.hurt_timer = HURT_FLASH_SECS;
        }
        sprite.prev_hp = entity.hp;

        let hurt = sprite.hurt_timer > 0.0;
        // Статичные (стоящие/лежащие) существа не двигаются: сравниваем
        // готовый трансформ с прошлым кадром и не трогаем Transform, если
        // ничего не изменилось. При тысячах существ это снимает
        // переинсёрт компонента и лишние change-detection лучи каждый кадр.
        let texture_changed = sprite.texture != texture;
        let transform_changed = !same_transform(&sprite.transform, &transform);
        // Материал зависит только от атласа (UV запечены в меш), а у существ
        // это всегда `AtlasKind::Sprites` — после спавна он не меняется.
        // Проверка оставлена на случай спрайтов из разных атласов.
        let material_changed = texture_changed && sprite.texture.kind != texture.kind;

        // Пишем компоненты через `Query`, а не через очередь `Commands`: для
        // тысяч существ поиск сущности/архетипа на каждый `insert` заметен,
        // а меш нужен только при смене текстуры.
        if texture_changed {
            let mesh = sprite_mesh(&atlases, texture, &mut meshes, &mut sprite_assets);
            if let Ok(mut current) = mesh_handles.get_mut(sprite.entity) {
                current.0 = mesh;
            }
            if material_changed {
                let material = world_sprite_material(
                    &atlases,
                    texture,
                    false,
                    &mut sprite_assets,
                    &mut materials,
                );
                if let Ok(mut current) = material_handles.get_mut(sprite.entity) {
                    current.0 = material;
                }
            }
            sprite.texture = texture;
        }
        if transform_changed {
            if let Ok(mut current) = transforms.get_mut(sprite.entity) {
                *current = transform;
            }
            sprite.transform = transform;
        }

        // Красная подсветка: копия текстуры с красной 30% альфой поверх —
        // краснеет именно рисунок, а не прямоугольник спрайта.
        match sprite.overlay {
            Some(overlay) if hurt => {
                // Overlay — тоже статичный квад: обновляем его только при
                // смене текстуры/позы, а не каждый кадр.
                if texture_changed {
                    let mesh = sprite_mesh(&atlases, texture, &mut meshes, &mut sprite_assets);
                    if let Ok(mut current) = mesh_handles.get_mut(overlay) {
                        current.0 = mesh;
                    }
                    if material_changed {
                        let material = world_sprite_material(
                            &atlases,
                            texture,
                            true,
                            &mut sprite_assets,
                            &mut materials,
                        );
                        if let Ok(mut current) = material_handles.get_mut(overlay) {
                            current.0 = material;
                        }
                    }
                }
                if transform_changed && let Ok(mut current) = transforms.get_mut(overlay) {
                    *current = transform;
                }
            }
            Some(overlay) => {
                sprite.overlay = None;
                commands.entity(overlay).despawn();
            }
            None if hurt => {
                let mesh = sprite_mesh(&atlases, texture, &mut meshes, &mut sprite_assets);
                let material = world_sprite_material(
                    &atlases,
                    texture,
                    true,
                    &mut sprite_assets,
                    &mut materials,
                );
                let overlay = commands
                    .spawn((Mesh3d(mesh), MeshMaterial3d(material), transform))
                    .id();
                sprite.overlay = Some(overlay);
            }
            None => {}
        }
    }

    // Невидимые существа (ушли с экрана или умерли) удаляются вместе со
    // спрайтом и overlay. `seen` сбрасывается у переживших кадр записей.
    sprites.map.retain(|_, sprite| {
        if std::mem::take(&mut sprite.seen) {
            return true;
        }
        commands.entity(sprite.entity).despawn();
        if let Some(overlay) = sprite.overlay.take() {
            commands.entity(overlay).despawn();
        }
        false
    });
}

/// Белый контур выделения существа в редакторе: подсветка под курсором
/// (`EditorSelection::hovered`) и открытое окно-инспектор (`selected`).
/// Контур — дилатированный белый силуэт текстуры (`world_outline_asset`),
/// нарисованный на канвасе с паддингом тем же трансформом, что у спрайта:
/// кольцо везде одной мировой толщины и не смещается при рисунке,
/// нецентрованном в текстуре. Рисуется только в наблюдателе; существо
/// ушло — контур снят.
pub(crate) fn update_selection_outlines(
    mut commands: Commands,
    state: Res<GameState>,
    selection: Res<EditorSelection>,
    acc: Res<TickAccumulator>,
    atlases: Option<Res<TextureAtlases>>,
    visuals: Res<EntitySpriteVisuals>,
    mut images: ResMut<Assets<Image>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut sprite_assets: ResMut<WorldSpriteAssets>,
    mut outlines: ResMut<SelectionOutlines>,
    camera: Query<(&Camera, &Transform), With<Camera2d>>,
    mut outline_transforms: Query<&mut Transform, Without<Camera2d>>,
    mut outline_materials: Query<&mut MeshMaterial3d<StandardMaterial>>,
) {
    let Some(world) = state.world.as_ref() else {
        if state.saving {
            return;
        }
        for (_, outline) in outlines.map.drain() {
            commands.entity(outline.entity).despawn();
        }
        return;
    };
    // Список существ с контуром: hovered и selected (без дубликатов),
    // только живые и только в режиме редактора. Максимум два id — массив
    // вместо `Vec` не аллоцирует.
    let ids = if state.mode == GameMode::Observer {
        let hovered = selection
            .hovered
            .filter(|&id| world.entities.get(id).is_some());
        let selected = selection.selected.filter(|&id| {
            world.entities.get(id).is_some_and(|entity| {
                Some(id) != hovered && !entity.is_inside_hut(world)
            })
        });
        [hovered, selected]
    } else {
        [None, None]
    };
    outlines.map.retain(|id, outline| {
        if ids.iter().flatten().any(|&want| want == *id) {
            return true;
        }
        commands.entity(outline.entity).despawn();
        false
    });
    if ids[0].is_none() && ids[1].is_none() {
        return;
    }
    let Some(atlases) = atlases else {
        return;
    };
    let Ok((_, camera_transform)) = camera.single() else {
        return;
    };
    let quad = world_sprite_quad(&mut meshes, &mut sprite_assets);
    // Контур рисуется чуть глубже сцены: он за спрайтом существа, но
    // перед рельефом.
    let back = camera_transform.rotation * -Vec3::Z * 0.05;
    let camera_up = camera_transform.rotation * Vec3::Y;
    for id in ids.into_iter().flatten() {
        let Some(entity) = world.entities.get(id) else {
            continue;
        };
        let pos = interpolate_pos(entity.prev_pos, entity.pos, &acc);
        let location = world_position(world, Vec2::new(pos.x, pos.y));
        let texture = atlases.entity(entity);
        // Трансформ ровно тот же, что у спрайта; масштаб домножается на
        // пад-факторы канваса контура (перевод текселей канваса в тексели
        // исходника), поэтому внутренняя область ложится на спрайт 1:1,
        // а кольцо везде ровно OUTLINE_THICKNESS_PX.
        let size = entity_sprite_size(entity.kind);
        let mut transform = entity_transform(
            location,
            camera_transform.rotation,
            camera_up,
            size,
            visuals.bottom_offset(texture),
            entity.facing == Facing::Left,
        );
        transform.translation += back;
        if let Some(outline) = outlines.map.get_mut(&id) {
            // Материал меняется вместе с текстурой (состояние/кадр
            // анимации): волк лёг — силуэт обязан смениться на лежачего,
            // иначе контур останется от прежнего состояния.
            if outline.texture != texture {
                let Some(asset) = world_outline_asset(
                    &mut images,
                    &atlases,
                    texture,
                    size,
                    &mut sprite_assets,
                    &mut materials,
                ) else {
                    continue;
                };
                transform.scale.x *= asset.pad.x;
                transform.scale.y *= asset.pad.y;
                if let Ok(mut current) = outline_materials.get_mut(outline.entity) {
                    current.0 = asset.material;
                }
                if let Ok(mut current) = outline_transforms.get_mut(outline.entity) {
                    *current = transform;
                    outline.transform = transform;
                }
                outline.texture = texture;
            } else {
                if let Some(asset) = sprite_assets.outlines.get(&texture) {
                    transform.scale.x *= asset.pad.x;
                    transform.scale.y *= asset.pad.y;
                }
                // Статичное существо не должно каждый кадр писать `Transform` и запускать propagation/change detection.
                if !same_transform(&outline.transform, &transform) && let Ok(mut current) = outline_transforms.get_mut(outline.entity) {
                    *current = transform;
                    outline.transform = transform;
                }
            }
        } else {
            // Текстура не загружена — силуэт построить не из чего:
            // контур появится на следующем кадре выделения.
            let Some(asset) = world_outline_asset(
                &mut images,
                &atlases,
                texture,
                size,
                &mut sprite_assets,
                &mut materials,
            ) else {
                continue;
            };
            transform.scale.x *= asset.pad.x;
            transform.scale.y *= asset.pad.y;
            let bevy_entity = commands
                .spawn((Mesh3d(quad.clone()), MeshMaterial3d(asset.material), transform))
                .id();
            outlines.map.insert(
                id,
                OutlineState {
                    entity: bevy_entity,
                    texture,
                    transform,
                },
            );
        }
    }
}

/// Совпадают ли трансформы спрайта (точное сравнение): у статичных существ
/// все три компонента получаются из тех же входных данных бит-в-бит.
fn same_transform(a: &Transform, b: &Transform) -> bool {
    a.translation == b.translation && a.rotation == b.rotation && a.scale == b.scale
}

/// Спрайт существа развёрнут к камере и стоит на поверхности тайла.
/// `location` — уже спроецированная мировая позиция существа, `camera_up` —
/// направление «вверх по экрану»: оба считаются один раз на кадр/цикл, чтобы
/// не повторять `world_position` и поворот камеры на каждое существо.
/// `bottom_offset` опускает квадрат, если у текстуры снизу прозрачная
/// полоса (видимые пиксели должны касаться земли).
fn entity_transform(
    location: Vec3,
    camera_rotation: Quat,
    camera_up: Vec3,
    size: Vec2,
    bottom_offset: f32,
    flip_x: bool,
) -> Transform {
    let mut transform = Transform::from_translation(
        location + camera_up * (size.y * (0.5 - bottom_offset)),
    )
    .with_rotation(camera_rotation);
    transform.scale = Vec3::new(if flip_x { -size.x } else { size.x }, size.y, 1.0);
    transform
}

/// Размер спрайта существа в пикселях мира.
pub(crate) fn entity_sprite_size(kind: EntityKind) -> Vec2 {
    match kind {
        EntityKind::Wolf => Vec2::splat(WOLF_SPRITE_PX),
        EntityKind::Human => Vec2::splat(PLAYER_SPRITE_PX),
        EntityKind::Rabbit => Vec2::splat(RABBIT_SPRITE_PX),
    }
}

/// Нужно ли рисовать счётчики лежащих предметов при данном масштабе камеры:
/// только на LOD 0 и только если на экране текст не мельче
/// `ITEM_COUNT_MIN_SCREEN_PX`. На крупных LOD текст не показывается вовсе.
pub(crate) fn item_counts_visible(scale: f32) -> bool {
    lod_for_scale(scale) == 0 && ITEM_COUNT_WORLD_PX / scale >= ITEM_COUNT_MIN_SCREEN_PX
}

pub(crate) fn update_item_count_labels(
    cameras: Query<&Projection, With<Camera2d>>,
    mut labels: Query<&mut Visibility, With<ItemCountLabel>>,
) {
    let Ok(projection) = cameras.single() else {
        return;
    };
    let Projection::Orthographic(orthographic) = projection else {
        return;
    };
    let visibility = if item_counts_visible(orthographic.scale) {
        Visibility::Visible
    } else {
        Visibility::Hidden
    };
    for mut label in &mut labels {
        // `set_if_neq` не ставит `Changed<Visibility>`, если значение прежнее:
        // иначе propagation и extraction счётчиков шли бы каждый кадр.
        label.set_if_neq(visibility);
    }
}

/// Геометрия декора одного блока, сгруппированная по атласу. Все квады
/// сливаются в один меш на атлас: в мире остаются единицы дочерних
/// Bevy-сущностей на блок вместо тысячи спрайтов-объектов. Визуал не
/// меняется — вершины считаются той же формулой, что у отдельных спрайтов.
#[derive(Default)]
pub(crate) struct BlockDecor {
    items: QuadBatch,
    sprites: QuadBatch,
    /// Счётчики количеств у лежащих предметов: они текстовые и остаются
    /// отдельными `Text2d`-детьми (их немного).
    labels: Vec<(Transform, String)>,
}

/// Буфер квадов одного атласа: позиции, UV и индексы для одного меша.
#[derive(Default)]
struct QuadBatch {
    positions: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    indices: Vec<u32>,
}

impl QuadBatch {
    /// Добавляет квад с трансформом. Порядок вершин и UV совпадает с
    /// `Rectangle` + `sprite_mesh`, поэтому картинка не сдвигается.
    fn push(&mut self, uv: [f32; 4], transform: &Transform) {
        let base = self.positions.len() as u32;
        // Квад — центр плюс две полуоси: два вращения вместо четырёх
        // (по одному на каждый угол).
        let half_x = transform.rotation * Vec3::new(transform.scale.x * 0.5, 0.0, 0.0);
        let half_y = transform.rotation * Vec3::new(0.0, transform.scale.y * 0.5, 0.0);
        let left = transform.translation - half_x;
        let right = transform.translation + half_x;
        let point = |v: Vec3| [v.x, v.y, v.z];
        // Порядок вершин как у Bevy `Rectangle`: (+h,+h), (−h,+h),
        // (−h,−h), (+h,−h). Это важно: UV назначаются именно в этом
        // порядке, иначе рисунок развернулся бы.
        self.positions.extend([
            point(right + half_y),
            point(left + half_y),
            point(left - half_y),
            point(right - half_y),
        ]);
        let [u0, v0, u1, v1] = uv;
        self.uvs
            .extend([[u1, v0], [u0, v0], [u0, v1], [u1, v1]]);
        self.indices
            .extend([base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    /// Собирает меш; пустой буфер не создаёт ассет.
    fn into_mesh(self) -> Option<Mesh> {
        if self.positions.is_empty() {
            return None;
        }
        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::RENDER_WORLD,
        );
        mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, self.positions);
        mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, self.uvs);
        mesh.insert_indices(Indices::U32(self.indices));
        Some(mesh)
    }
}

impl BlockDecor {
    /// Добавляет один плоский/билборд-квад в буфер своего атласа.
    fn push(&mut self, texture: AtlasTexture, uv: [f32; 4], transform: Transform) {
        match texture.kind {
            AtlasKind::Items => self.items.push(uv, &transform),
            AtlasKind::Sprites => self.sprites.push(uv, &transform),
            // Частицы не запекаются в меши блоков: у них свой атлас и
            // отдельный рендер.
            AtlasKind::Particles => {}
        }
    }

    /// Крест из двух вертикальных квадов (костёр, культуры): та же геометрия,
    /// что была у отдельных спрайтов.
    fn push_cross(
        &mut self,
        texture: AtlasTexture,
        uv: [f32; 4],
        anchor: Vec3,
        edge: f32,
        height: f32,
    ) {
        let center = anchor + Vec3::Z * height * 0.5;
        let first = Transform::from_translation(center)
            .with_rotation(Quat::from_rotation_x(std::f32::consts::FRAC_PI_2))
            .with_scale(Vec3::new(edge, height, 1.0));
        // Вторая стена довёрнута вокруг Z на 90° — вдоль другой оси тайла.
        let second = Transform::from_translation(center)
            .with_rotation(
                Quat::from_rotation_z(std::f32::consts::FRAC_PI_2) * Quat::from_rotation_x(std::f32::consts::FRAC_PI_2),
            )
            .with_scale(Vec3::new(edge, height, 1.0));
        self.push(texture, uv, first);
        self.push(texture, uv, second);
    }

    /// Плоский декаль на поверхность тайла (склад).
    fn push_decal(
        &mut self,
        texture: AtlasTexture,
        uv: [f32; 4],
        anchor: Vec3,
        scale: f32,
    ) {
        let edge = WORLD_TILE_SIZE * scale;
        let transform = Transform::from_translation(anchor + Vec3::Z * DECAL_Z_OFFSET)
            .with_scale(Vec3::new(edge, edge, 1.0));
        self.push(texture, uv, transform);
    }

    /// Создаёт дочерние меши блока и текстовые счётчики. Один меш на атлас
    /// (до двух на блок) вместо сущности на каждый объект.
    pub(crate) fn spawn(
        self,
        parent: &mut EntityCommands,
        atlases: &TextureAtlases,
        meshes: &mut Assets<Mesh>,
        materials: &mut Assets<StandardMaterial>,
        sprite_assets: &mut WorldSpriteAssets,
        font: &Handle<Font>,
    ) -> Vec<Handle<Mesh>> {
        let items = self.items.into_mesh();
        let sprites = self.sprites.into_mesh();
        let mut handles = Vec::with_capacity(2);
        parent.with_children(|parent| {
            for (kind, mesh) in [(AtlasKind::Items, items), (AtlasKind::Sprites, sprites)] {
                let Some(mesh) = mesh else {
                    continue;
                };
                let material = atlas_material(atlases, kind, false, sprite_assets, materials);
                let handle = meshes.add(mesh);
                handles.push(handle.clone());
                parent.spawn((
                    Mesh3d(handle),
                    MeshMaterial3d(material),
                    Transform::default(),
                ));
            }
            for (transform, text) in self.labels {
                // Счётчик растрируется крупным шрифтом и уменьшается
                // трансформом: при font_size = 4 глифы состоят из
                // нескольких пикселей и на экране выглядят мылом.
                parent.spawn((
                    Text2d::new(text),
                    Visibility::Visible,
                    ItemCountLabel,
                    TextFont {
                        font: font.clone().into(),
                        font_size: ITEM_COUNT_FONT_SIZE.into(),
                        ..default()
                    },
                    TextColor(Color::WHITE),
                    transform,
                ));
            }
        });
        handles
    }
}

/// Спавнит весь декор блока: объекты/постройки, культуры и предметы.
/// `step` — сторона блока в тайлах (своя для LOD: 16/32/64). Вызывается
/// при сборке и обновлении блока; внутри — батчинг по атласам.
pub(crate) fn spawn_block_decor(
    parent: &mut EntityCommands,
    meshes: &mut Assets<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    sprite_assets: &mut WorldSpriteAssets,
    world: &World,
    block: BlockPos,
    step: i32,
    origin: Vec3,
    camera_rotation: Quat,
    atlases: &TextureAtlases,
    font: &Handle<Font>,
) -> Vec<Handle<Mesh>> {
    let offsets = sprite_assets.decor_offsets(camera_rotation);
    let mut decor = BlockDecor::default();
    collect_objects(
        &mut decor,
        atlases,
        world,
        block,
        step,
        origin,
        camera_rotation,
        offsets,
        sprite_assets,
    );
    collect_crops(&mut decor, atlases, world, block, step, origin);
    collect_items(
        &mut decor,
        atlases,
        world,
        block,
        step,
        origin,
        camera_rotation,
        offsets,
    );
    decor.spawn(parent, atlases, meshes, materials, sprite_assets, font)
}

/// Собирает объекты блока в батч. Объекты и постройки — camera-facing
/// спрайты с UV, запечёнными в общий меш; костёр — крест; склад — декаль.
fn collect_objects(
    decor: &mut BlockDecor,
    atlases: &TextureAtlases,
    world: &World,
    block: BlockPos,
    step: i32,
    origin: Vec3,
    camera_rotation: Quat,
    offsets: DecorOffsets,
    sprite_assets: &mut WorldSpriteAssets,
) {
    let bx0 = block.x * step;
    let by0 = block.y * step;
    let chunks_per_block = step / CHUNK_SIZE as i32;
    let cps = world.chunks_per_side as i32;

    for cy in 0..chunks_per_block {
        for cx in 0..chunks_per_block {
            let cpx = bx0.div_euclid(CHUNK_SIZE as i32) + cx;
            let cpy = by0.div_euclid(CHUNK_SIZE as i32) + cy;
            if cpx < 0 || cpy < 0 || cpx >= cps || cpy >= cps {
                continue;
            }
            let chunk = world.chunk(ChunkPos { x: cpx as u32, y: cpy as u32 });
            for (&idx, obj) in &chunk.objects {
                let tile_x = cpx * CHUNK_SIZE as i32 + (idx % CHUNK_SIZE as u8) as i32;
                let tile_y = cpy * CHUNK_SIZE as i32 + (idx / CHUNK_SIZE as u8) as i32;
                // Высота читается из уже взятого чанка: `world_position`
                // на каждый объект снова искал бы чанк и делал div/mod.
                let tile_world = Vec3::new(
                    (tile_x as f32 + 0.5) * WORLD_TILE_SIZE,
                    (tile_y as f32 + 0.5) * WORLD_TILE_SIZE,
                    height_to_world(chunk.heights.get(idx as usize)),
                );
                let anchor = tile_world - origin;
                match obj.kind {
                    ObjectKind::Building(BuildingKind::Campfire) => {
                        let texture = atlases.campfire_cross();
                        let uv = atlases.uv(texture);
                        decor.push_cross(
                            texture,
                            uv,
                            anchor,
                            WORLD_TILE_SIZE,
                            TILE_SIZE * 0.6,
                        );
                    }
                    ObjectKind::Building(BuildingKind::Storage) => {
                        let texture = atlases.storage_flat();
                        let uv = atlases.uv(texture);
                        decor.push_decal(texture, uv, anchor, 1.0);
                    }
                    _ => {
                        let texture = atlases.object(obj);
                        let uv = atlases.uv(texture);
                        // Тряска от удара топором — только у деревьев.
                        let shake = if matches!(
                            obj.kind,
                            ObjectKind::Tree | ObjectKind::AppleTree
                        ) {
                            sprite_assets.tree_shake(TilePos {
                                x: tile_x,
                                y: tile_y,
                            })
                        } else {
                            Vec3::ZERO
                        };
                        // Размер по текстуре берётся из кэша: массовая
                        // пересборка LOD-0 блоков не пересчитывает его
                        // для каждого дерева/куста.
                        let size = sprite_assets.object_size(atlases.source_size(texture));
                        let height = size.y * 0.5;
                        // Сдвиг вниз по экрану — в плоскости земли, без
                        // изменения высоты: спрайт «стоит» на тайле, но
                        // не уходит под рельеф.
                        let mut transform = Transform::from_translation(
                            anchor + offsets.camera_up * height + offsets.object_drop + shake,
                        )
                        .with_rotation(camera_rotation);
                        transform.scale = Vec3::new(size.x, size.y, 1.0);
                        decor.push(texture, uv, transform);
                    }
                }
            }
        }
    }
}

/// Небольшой z-сдвиг декаля над рельефом против z-fighting.
pub(crate) const DECAL_Z_OFFSET: f32 = 0.02;

/// Размер спрайта по размерам исходной текстуры: 64 px → 1.6 тайла,
/// 128 px → 3.2 тайла. Постройки используют то же правило, что и природные
/// объекты, — крупнее, чтобы детализация 128 px читалась на экране.
pub(crate) fn object_sprite_size(texture_size: UVec2) -> Vec2 {
    const TILES_PER_64PX: f32 = 1.6;
    let scale = TILES_PER_64PX * TILE_SIZE / 64.0;
    Vec2::new(texture_size.x as f32 * scale, texture_size.y as f32 * scale)
}

/// Высота креста культуры, мировых единиц (как у костра — часть тайла).
const CROP_HEIGHT: f32 = TILE_SIZE * 0.55;

/// Собирает культуры блока крестами (как костёр) в общий батч.
fn collect_crops(
    decor: &mut BlockDecor,
    atlases: &TextureAtlases,
    world: &World,
    block: BlockPos,
    step: i32,
    origin: Vec3,
) {
    let bx0 = block.x * step;
    let by0 = block.y * step;
    let chunks_per_block = step / CHUNK_SIZE as i32;
    let cps = world.chunks_per_side as i32;

    for cy in 0..chunks_per_block {
        for cx in 0..chunks_per_block {
            let cpx = bx0.div_euclid(CHUNK_SIZE as i32) + cx;
            let cpy = by0.div_euclid(CHUNK_SIZE as i32) + cy;
            if cpx < 0 || cpy < 0 || cpx >= cps || cpy >= cps {
                continue;
            }
            let chunk = world.chunk(ChunkPos { x: cpx as u32, y: cpy as u32 });
            for (&idx, crop) in &chunk.crops {
                let tile = TilePos {
                    x: cpx * CHUNK_SIZE as i32 + (idx % CHUNK_SIZE as u8) as i32,
                    y: cpy * CHUNK_SIZE as i32 + (idx / CHUNK_SIZE as u8) as i32,
                };
                let tile_world = Vec3::new(
                    (tile.x as f32 + 0.5) * WORLD_TILE_SIZE,
                    (tile.y as f32 + 0.5) * WORLD_TILE_SIZE,
                    height_to_world(chunk.heights.get(idx as usize)),
                );
                let texture = atlases.crop(crop.kind, crop.stage);
                let uv = atlases.uv(texture);
                decor.push_cross(
                    texture,
                    uv,
                    tile_world - origin,
                    WORLD_TILE_SIZE,
                    CROP_HEIGHT,
                );
            }
        }
    }
}

/// Собирает предметы на тайлах блока (слой `Chunk.items`) в общий батч.
/// Счётчики количеств складываются в `labels` и спавнятся текстом.
fn collect_items(
    decor: &mut BlockDecor,
    atlases: &TextureAtlases,
    world: &World,
    block: BlockPos,
    step: i32,
    origin: Vec3,
    camera_rotation: Quat,
    offsets: DecorOffsets,
) {
    let bx0 = block.x * step;
    let by0 = block.y * step;
    let chunks_per_block = step / CHUNK_SIZE as i32;
    let cps = world.chunks_per_side as i32;

    for cy in 0..chunks_per_block {
        for cx in 0..chunks_per_block {
            let cpx = bx0.div_euclid(CHUNK_SIZE as i32) + cx;
            let cpy = by0.div_euclid(CHUNK_SIZE as i32) + cy;
            if cpx < 0 || cpy < 0 || cpx >= cps || cpy >= cps {
                continue;
            }
            let chunk = world.chunk(ChunkPos { x: cpx as u32, y: cpy as u32 });
            for (&idx, stack) in &chunk.items {
                let tile = TilePos {
                    x: cpx * CHUNK_SIZE as i32 + (idx % CHUNK_SIZE as u8) as i32,
                    y: cpy * CHUNK_SIZE as i32 + (idx / CHUNK_SIZE as u8) as i32,
                };
                let tile_world = Vec3::new(
                    (tile.x as f32 + 0.5) * WORLD_TILE_SIZE,
                    (tile.y as f32 + 0.5) * WORLD_TILE_SIZE,
                    height_to_world(chunk.heights.get(idx as usize)),
                );
                let local = tile_world - origin;
                let item_anchor = local + Vec3::Z;
                let texture = atlases.item(stack.kind);
                let uv = atlases.uv(texture);
                let item_size = Vec2::splat(TILE_SIZE * 0.6 * GROUND_ITEM_SCALE);
                let mut transform =
                    Transform::from_translation(item_anchor + offsets.item_offset) .with_rotation(camera_rotation);
                transform.scale = Vec3::new(item_size.x, item_size.y, 1.0);
                decor.push(texture, uv, transform);
                if stack.count > 1 {
                    let label_anchor = item_anchor
                        + offsets.item_offset + Vec3::new(TILE_SIZE * 0.25, -TILE_SIZE * 0.25, 2.0);
                    decor.labels.push((
                        Transform::from_translation(label_anchor)
                            .with_rotation(camera_rotation)
                            .with_scale(Vec3::splat(ITEM_COUNT_SCALE)),
                        stack.count.to_string(),
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod ground_item_tests {
    use super::*;

    #[test]
    fn ground_item_offset_moves_down_on_screen_without_changing_height() {
        let camera_rotation = Quat::from_rotation_z(0.4) * Quat::from_rotation_x(-std::f32::consts::FRAC_PI_6);
        let camera_up = camera_rotation * Vec3::Y;
        let camera_right = camera_rotation * Vec3::X;
        let offset = ground_screen_vertical_offset(camera_rotation, GROUND_ITEM_SCREEN_OFFSET);
        assert!(offset.z.abs() < f32::EPSILON);
        assert!((offset.dot(camera_up) - GROUND_ITEM_SCREEN_OFFSET).abs() < 1e-4);
        assert!(offset.dot(camera_right).abs() < 1e-4);
    }

    /// Батчинг декора: квад даёт 4 вершины и 6 индексов, UV идут в том же порядке, что у `Rectangle`-спрайта (визуал не меняется).
    #[test]
    fn quad_batch_bakes_transform_and_uv_order() {
        let mut batch = QuadBatch::default();
        let transform = Transform::from_translation(Vec3::new(2.0, 3.0, 4.0))
            .with_scale(Vec3::new(2.0, 4.0, 1.0));
        batch.push([0.1, 0.2, 0.3, 0.4], &transform);

        assert_eq!(batch.positions.len(), 4);
        assert_eq!(batch.uvs.len(), 4);
        assert_eq!(batch.indices, vec![0, 1, 2, 0, 2, 3]);
        // Локальные углы Rectangle ±0.5, масштаб 2×4, центр (2,3,4).
        assert_eq!(batch.positions[0], [3.0, 5.0, 4.0]);
        assert_eq!(batch.positions[2], [1.0, 1.0, 4.0]);
        assert_eq!(batch.uvs[0], [0.3, 0.2]);
        assert_eq!(batch.uvs[2], [0.1, 0.4]);
    }

    /// Полуоси квада должны давать те же углы, что и старое вращение
    /// каждого угла, включая отрицательный масштаб (flip_x).
    #[test]
    fn quad_batch_rotated_matches_per_corner_formula() {
        let rotation = Quat::from_rotation_z(0.37) * Quat::from_rotation_x(0.21);
        let scale = Vec3::new(-2.0, 3.0, 1.0);
        let transform = Transform::from_translation(Vec3::new(1.5, -2.0, 0.25))
            .with_rotation(rotation)
            .with_scale(scale);
        let mut batch = QuadBatch::default();
        batch.push([0.0, 0.0, 1.0, 1.0], &transform);

        let corners = [(0.5, 0.5), (-0.5, 0.5), (-0.5, -0.5), (0.5, -0.5)];
        for (i, (x, y)) in corners.into_iter().enumerate() {
            let expected = rotation * Vec3::new(x * scale.x, y * scale.y, 0.0)
                + transform.translation;
            let actual = Vec3::from_array(batch.positions[i]);
            assert!((actual - expected).length() < 1e-5);
        }
    }

    /// Общий квад контура должен иметь тот же формат вершин, что и декор:
    /// без нормалей, только POSITION + UV_0.
    #[test]
    fn unit_quad_has_decor_vertex_layout() {
        let mesh = unit_quad_mesh();
        assert!(mesh.attribute(Mesh::ATTRIBUTE_POSITION).is_some());
        assert!(mesh.attribute(Mesh::ATTRIBUTE_UV_0).is_some());
        assert!(mesh.attribute(Mesh::ATTRIBUTE_NORMAL).is_none());
        assert_eq!(mesh.count_vertices(), 4);
    }
}

#[cfg(test)]
mod sprite_system_tests {
    use super::*;

    /// Проверка, что запросы систем не конфликтуют по доступу: Bevy паникует
    /// при инициализации таких систем, а `cargo check` это не ловит.
    #[test]
    fn sprite_systems_have_no_query_conflicts() {
        use bevy::ecs::system::RunSystemOnce;

        let mut world = bevy::ecs::world::World::new();
        world.init_resource::<GameState>();
        world.init_resource::<TickAccumulator>();
        world.init_resource::<Time>();
        world.init_resource::<EntitySpriteVisuals>();
        world.init_resource::<WorldSpriteAssets>();
        world.init_resource::<EntitySprites>();
        world.init_resource::<ItemEntitySprites>();
        world.init_resource::<SelectionOutlines>();
        world.init_resource::<EditorSelection>();
        world.init_resource::<Assets<Mesh>>();
        world.init_resource::<Assets<StandardMaterial>>();
        world.init_resource::<Assets<Image>>();

        world.run_system_once(update_item_entity_sprites).unwrap();
        world.run_system_once(update_entity_sprites).unwrap();
        world.run_system_once(update_selection_outlines).unwrap();
    }

    /// Тряска помечает тайл грязным только при реальном изменении смещения,
    /// а после затухания возвращает его в ноль ровно один раз.
    #[test]
    fn tree_shake_dirty_only_on_change() {
        use crate::simulation::world::{TreeChop, WorldSize};

        let pos = TilePos { x: 1, y: 1 };
        let mut sim = World::new(WorldSize::new(16), 0);
        sim.tree_chops.insert(pos, TreeChop { hits: 1, last_tick: 10 });
        let mut assets = WorldSpriteAssets::default();
        let rotation = Quat::IDENTITY;

        // Первый кадр: смещение появилось из нуля — тайл грязный.
        assert!(assets.update_tree_shakes(&sim, 10, rotation));
        assert_eq!(assets.shaken_tiles(), &[pos]);
        // Тот же тик: смещение не изменилось, пересборка не нужна.
        assert!(!assets.update_tree_shakes(&sim, 10, rotation));
        assert!(assets.shaken_tiles().is_empty());
        // Новый тик: смещение изменилось.
        assert!(assets.update_tree_shakes(&sim, 11, rotation));
        assert_eq!(assets.shaken_tiles(), &[pos]);

        // Тряска закончилась: тайл ещё раз грязный, смещение сброшено.
        let end_tick = 10 + TREE_SHAKE_TICKS;
        assert!(assets.update_tree_shakes(&sim, end_tick, rotation));
        assert_eq!(assets.shaken_tiles(), &[pos]);
        assert_eq!(assets.tree_shake(pos), Vec3::ZERO);
        // Дальше прогресс рубки есть, но тряски уже нет — тишина.
        assert!(!assets.update_tree_shakes(&sim, end_tick + 1, rotation));
        assert!(assets.shaken_tiles().is_empty());
    }
}
