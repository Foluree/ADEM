//! Мир: размер, чанки со слоями, доступ к тайлам и объектам.

use std::collections::HashMap;

use super::chunk::{Chunk, ResourceDeposit, TerrainTiles, CHUNK_SIZE};
use super::climate::{build_climate_maps, ClimateMap, MoistureMap};
use super::combat::{Projectile, StuckSpear};
use super::containers::Container;
use super::crafts::CraftBook;
use super::crops::Crop;
use super::entities::{EntityStore, FaunaScratch, HumanGoal, LandSearchScratch};
use super::heightmap::SEA_LEVEL;
use super::item_entity::{ItemEntities, ItemEntity, ItemScratch};
use super::items::ItemStack;
use super::knowledge::KnowledgeCatalog;
use super::objects::{BuildingKind, ObjectKind, WorldObject};
use super::settlement::Settlements;
use super::spatial_index::ObjectIndex;
#[allow(unused_imports)]
use super::tile::{ResourceKind, TileType};

/// Размер мира в тайлах по стороне.
///
/// Значение произвольное (задаётся полем ввода в UI), а не пресетом.
/// Конструктор зажимает его в допустимые пределы и выравнивает на чанк,
/// чтобы сетка чанков покрывала мир без «хвостов».
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WorldSize {
    side: u32,
}

impl WorldSize {
    /// Минимальная сторона мира.
    pub const MIN: u32 = 128;
    /// Максимальная сторона мира.
    pub const MAX: u32 = 16384;

    /// Создаёт размер мира из произвольного числа: зажимает в [MIN, MAX]
    /// и округляет вниз до кратности чанку (16 тайлов).
    pub fn new(side: u32) -> Self {
        let side = side.clamp(Self::MIN, Self::MAX);
        let side = side - side % CHUNK_SIZE as u32;
        Self { side }
    }
    /// Сторона мира в тайлах.
    pub fn tiles(self) -> u32 {
        self.side
    }
    /// Подпись для UI.
    pub fn label(self) -> String {
        format!("{}×{}", self.side, self.side)
    }
}

/// Размер одного тайла в мировых единицах (пикселях).
pub const TILE_SIZE: f32 = 16.0;

/// Позиция тайла в мире (в тайлах).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TilePos {
    pub x: i32,
    pub y: i32,
}

/// Позиция чанка (в чанках).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ChunkPos {
    pub x: u32,
    pub y: u32,
}

/// Позиция в непрерывных координатах тайлов. Сущности не привязаны к сетке.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct WorldPos {
    pub x: f32,
    pub y: f32,
}

impl WorldPos {
    /// Позиция в центре тайла.
    pub fn of_tile_center(pos: TilePos) -> Self {
        Self {
            x: pos.x as f32 + 0.5,
            y: pos.y as f32 + 0.5,
        }
    }

    /// Тайл, в котором находится точка (округление вниз по обеим осям).
    pub fn tile(self) -> TilePos {
        TilePos {
            x: self.x.floor() as i32,
            y: self.y.floor() as i32,
        }
    }

    /// Расстояние до другой позиции, тайлов.
    pub fn dist(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }
}

/// Мир целиком.
pub struct World {
    pub size: WorldSize,
    /// Seed, которым мир сгенерирован; понадобится сохранениям.
    pub seed: u64,
    pub chunks_per_side: u32,
    pub chunks: Vec<Chunk>,
    /// Существа мира: самостоятельные сущности, не свойства тайлов.
    pub entities: EntityStore,
    /// Температура окружения, ℃. Считается из календаря (месяц + время
    /// суток, `simulation/climate.rs`) и обновляется app-слоем каждый тик.
    /// Локальный климат появится вместе с погодой. Читают UI и будущие
    /// потребности.
    pub ambient_temperature_c: f32,
    /// Базовая карта температуры (широта + крупный шум) по ячейке 2×2.
    /// Не сохраняется: детерминирована seed; высота применяется при чтении.
    pub climate: ClimateMap,
    /// Карта влажности по ячейке 2×2 (`u8`, 0..255). Генерация учитывает
    /// прибрежную добавку, поэтому карта сохраняется вместе с миром.
    pub moisture: MoistureMap,
    /// Снаряды в полёте (стрелы, брошенные копья) — см. `combat`.
    pub projectiles: Vec<Projectile>,
    /// Копья, воткнувшиеся в землю; живут до подбора игроком.
    pub stuck_spears: Vec<StuckSpear>,
    /// Следующий идентификатор снаряда (для рендера); 0 — «нет id».
    pub next_projectile_id: u64,
    /// Дроп-сущности предметов (MC-стиль): разброс, автоподбор, despawn.
    pub item_entities: ItemEntities,
    /// Прогресс ломания построек (транзиент, в сейв не пишется): тики
    /// непрерывного зажатия ЛКМ по постройке. Ключ — тайл постройки.
    pub building_breaks: HashMap<TilePos, BuildingBreak>,
    /// Жители своих домов.
    pub hut_claims: HashMap<TilePos, HutClaim>,
    /// Прогресс рубки деревьев (транзиент, в сейв не пишется): число
    /// принятых ударов топором по тайлу и тик последнего удара. Ключ —
    /// тайл дерева; дерево падает с `TREE_CHOP_HITS`-го удара.
    pub tree_chops: HashMap<TilePos, TreeChop>,
    /// Переиспользуемые буферы поведения фауны (снимки, пространственные
    /// сетки): не сохраняются и не влияют на детерминизм.
    pub(crate) fauna_scratch: FaunaScratch,
    /// Переиспользуемые буферы тика существ (список умерших).
    pub(crate) entity_scratch: EntityScratch,
    /// Переиспользуемые буферы ИИ людей (списки id/позиций на тик).
    pub(crate) ai_scratch: AiScratch,
    /// Переиспользуемые буферы BFS поиска суши.
    pub(crate) land_scratch: LandSearchScratch,
    /// Переиспользуемые буферы поиска едоков у дропа.
    pub(crate) item_scratch: ItemScratch,
    /// Статичные карточки технологий/SI. Не сохраняется: данные читаются
    /// из `data/` при старте игры и после загрузки сейва.
    pub knowledge: KnowledgeCatalog,
    /// Книга рецептов нужна ИИ для крафта. Не сохраняется.
    pub craft_book: CraftBook,
    /// Поселения вокруг костров (сохраняются).
    pub settlements: Settlements,
    /// Разреженный индекс объектов: поиск ресурсов/построек по ячейкам
    /// вместо полного скана радиуса. Не сохраняется, перестраивается после
    /// генерации и загрузки.
    pub(crate) object_index: ObjectIndex,
    /// Тайлы, где симуляция изменила объект (ИИ построил/сломал).
    /// Transient: app переносит их в `DirtyTiles::decor`.
    pub render_dirty: Vec<TilePos>,
}

/// Накопленный прогресс ломания постройки (simulation/actions.rs).
#[derive(Clone, Copy, Debug)]
pub struct BuildingBreak {
    /// Тиков непрерывного зажатия накоплено.
    pub progress: u16,
    /// Тик последнего удара: большой зазор сбрасывает прогресс.
    pub last_tick: u64,
}

/// Накопленный прогресс рубки дерева (simulation/actions.rs).
#[derive(Clone, Copy, Debug)]
pub struct TreeChop {
    /// Принятых ударов топором накоплено.
    pub hits: u8,
    /// Тик последнего удара: большой зазор сбрасывает счёт.
    pub last_tick: u64,
}

/// Переиспользуемые буферы тика существ: список умерших от голода
/// (иначе `Vec` выделялся бы каждый тик при тысячах существ).
#[derive(Default)]
pub(crate) struct EntityScratch {
    /// id существ, у которых HP упало до нуля: смерть исполняется после
    /// обхода FSM, когда мир можно занять целиком.
    pub(crate) dead: Vec<u64>,
}

/// Переиспользуемые буферы ИИ людей: списки id на тик и снимки позиций
/// для провокаций волков.
#[derive(Default)]
pub(crate) struct AiScratch {
    pub(crate) human_ids: Vec<u64>,
    pub(crate) positions: Vec<(u64, WorldPos)>,
    pub(crate) provoked: Vec<u64>,
    pub(crate) killed: Vec<u64>,
    /// Заявки на завершение изучения: (тик, entity, индекс знания).
    /// Заполняются ИИ и разбираются app-слоем после тика существ.
    pub(crate) study_requests: Vec<(u64, u64, u16)>,
}

/// Число мест в шалаше.
pub const HUT_CAPACITY: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HutClaim {
    pub residents: [u64; HUT_CAPACITY],
}

impl World {
    /// Сколько чанков по стороне для данного размера мира.
    pub fn chunks_per_side(size: WorldSize) -> u32 {
        size.tiles() / CHUNK_SIZE as u32
    }

    /// Оценка расхода ОЗУ миром в байтах (для F3-панели): чанки с рельефом,
    /// высотами и разреженными слоями, существа, снаряды, планировщик. Приближение
    /// без учёта аллокатора: ёмкости × размер записи, hashbrown с запасом
    /// на байт управления и загрузку 7/8. Итог делить на байты/тайл —
    /// основной показатель бюджета памяти (ARCHITECTURE 3.1).
    pub fn memory_bytes(&self) -> u64 {
        const fn size_of<T>() -> u64 {
            std::mem::size_of::<T>() as u64
        }
        // Оценка разреженного слоя: (ключ, значение) + байт управления, ×8/7.
        const fn map_bytes<K, V>(len: usize) -> u64 {
            (len as u64) * (size_of::<(K, V)>() + 2) * 8 / 7
        }

        let mut bytes = (self.chunks.capacity() as u64) * size_of::<Chunk>();
        for chunk in &self.chunks {
            if matches!(chunk.terrain, TerrainTiles::Full(_)) {
                // Отдельная аллокация Box<[TileType; 256]>.
                bytes += 256 * size_of::<TileType>();
            }
            bytes += chunk.heights.memory_bytes();
            bytes += map_bytes::<u8, ResourceDeposit>(chunk.resources.len());
            bytes += map_bytes::<u8, WorldObject>(chunk.objects.len());
            bytes += map_bytes::<u8, ItemStack>(chunk.items.len());
            bytes += map_bytes::<u8, Crop>(chunk.crops.len());
            bytes += map_bytes::<u8, Container>(chunk.containers.len());
        }
        bytes += (self.entities.len() as u64) * size_of::<super::entities::SimEntity>();
        bytes += (self.projectiles.capacity() as u64) * size_of::<Projectile>();
        bytes += (self.stuck_spears.capacity() as u64) * size_of::<StuckSpear>();
        bytes += (self.item_entities.len() as u64) * size_of::<ItemEntity>();
        bytes += map_bytes::<TilePos, BuildingBreak>(self.building_breaks.len());
        bytes += map_bytes::<TilePos, HutClaim>(self.hut_claims.len());
        bytes += map_bytes::<TilePos, TreeChop>(self.tree_chops.len());
        bytes += self.settlements.memory_bytes();
        bytes += self.climate.memory_bytes();
        bytes += self.moisture.memory_bytes();
        bytes
    }

    /// Создать пустой мир заданного размера.
    pub fn new(size: WorldSize, seed: u64) -> Self {
        let cps = Self::chunks_per_side(size);
        let chunks = (0..cps * cps).map(|_| Chunk::empty()).collect();
        let (climate, moisture) = build_climate_maps(size.tiles(), seed);
        Self {
            size,
            seed,
            chunks_per_side: cps,
            chunks,
            entities: EntityStore::default(),
            ambient_temperature_c: 24.0,
            climate,
            moisture,
            projectiles: Vec::new(),
            stuck_spears: Vec::new(),
            next_projectile_id: 0,
            item_entities: ItemEntities::default(),
            building_breaks: HashMap::new(),
            hut_claims: HashMap::new(),
            tree_chops: HashMap::new(),
            fauna_scratch: FaunaScratch::default(),
            entity_scratch: EntityScratch::default(),
            ai_scratch: AiScratch::default(),
            land_scratch: LandSearchScratch::default(),
            item_scratch: ItemScratch::default(),
            knowledge: KnowledgeCatalog::empty(),
            craft_book: CraftBook::default(),
            settlements: Settlements::default(),
            object_index: ObjectIndex::default(),
            render_dirty: Vec::new(),
        }
    }

    /// Загружает статичные данные, которые не входят в сейв: карточки знаний 
    /// и книгу рецептов. Вызывается app-слоем после генерации или загрузки мира.
    pub fn load_static_data(&mut self) {
        self.knowledge = KnowledgeCatalog::load_default();
        let loaded = CraftBook::load_dir("data/crafts");
        for error in &loaded.errors {
            eprintln!("crafts: {error}");
        }
        self.craft_book = loaded.book;
    }

    /// Ссылка на чанк по его позиции.
    pub fn chunk(&self, pos: ChunkPos) -> &Chunk {
        &self.chunks[(pos.y * self.chunks_per_side + pos.x) as usize]
    }

    /// Мутабельная ссылка на чанк по его позиции.
    pub fn chunk_mut(&mut self, pos: ChunkPos) -> &mut Chunk {
        let idx = (pos.y * self.chunks_per_side + pos.x) as usize;
        &mut self.chunks[idx]
    }

    /// Вид тайла без ресурса — только рельеф. Горячий путь для меша и генерации.
    pub fn terrain_kind(&self, pos: TilePos) -> TileType {
        let (cpos, idx) = split_tile_pos(pos);
        self.chunk(cpos).terrain.get(idx as usize)
    }

    /// Меняет рельеф тайла.
    pub fn set_terrain(&mut self, pos: TilePos, kind: TileType) {
        let (cpos, idx) = split_tile_pos(pos);
        self.chunk_mut(cpos).terrain.set(idx as usize, kind);
    }

    /// Точная высота тайла (0..255). `None` — позиция вне мира.
    /// Высоты хранятся слоем чанка и не зависят от вида рельефа.
    #[inline]
    pub fn height(&self, pos: TilePos) -> Option<u8> {
        let side = self.size.tiles() as i32;
        if pos.x < 0 || pos.y < 0 || pos.x >= side || pos.y >= side {
            return None;
        }
        let (cpos, idx) = split_tile_pos(pos);
        Some(self.chunk(cpos).heights.get(idx as usize))
    }

    /// Высота тайла или запасное значение вне мира.
    #[inline]
    pub fn height_or(&self, pos: TilePos, fallback: u8) -> u8 {
        self.height(pos).unwrap_or(fallback)
    }

    /// Локальная температура в тайле, ℃: глобальный сезонный ambient +
    /// широтная карта + падение с высотой. O(1), без обновления карты.
    pub fn local_temperature_c(&self, pos: TilePos) -> f32 {
        let height = self.height_or(pos, SEA_LEVEL);
        self.climate
            .local_temperature_c(self.ambient_temperature_c, pos.x, pos.y, height)
    }

    /// Записывает высоту тайла. Возвращает `true`, если значение изменилось.
    /// Смена высоты не меняет вид рельефа: это независимые слои.
    pub fn set_height(&mut self, pos: TilePos, height: u8) -> bool {
        let side = self.size.tiles() as i32;
        if pos.x < 0 || pos.y < 0 || pos.x >= side || pos.y >= side {
            return false;
        }
        let (cpos, idx) = split_tile_pos(pos);
        let heights = &mut self.chunk_mut(cpos).heights;
        let changed = heights.set(idx as usize, height);
        if changed {
            // Правка могла выровнять весь чанк: схлопываем в Uniform сразу,
            // чтобы слой не оставался плотным после кисти высот.
            heights.try_compress();
        }
        changed
    }

    /// Меняет ресурс тайла; `None` или нулевое количество убирает запись —
    /// слой разреженный, пустые тайлы в нём не хранятся.
    #[cfg(test)]// генерация пишет слой чанка напрямую; API нужен тестам
    pub fn set_resource(&mut self, pos: TilePos, kind: ResourceKind, amount: u16) {
        let (cpos, idx) = split_tile_pos(pos);
        let chunk = self.chunk_mut(cpos);
        if kind == ResourceKind::None || amount == 0 {
            chunk.resources.remove(&idx);
        } else {
            chunk.resources.insert(idx, ResourceDeposit { kind, amount });
        }
    }

    /// Ставит объект на тайл или убирает его (один объект на тайл:
    /// повторная запись перезаписывает).
    pub fn set_object(&mut self, pos: TilePos, obj: Option<WorldObject>) {
        let old = self.object_at(pos).copied();
        if old == obj {
            return;
        }
        if let Some(old) = old {
            self.object_index.remove(pos, old.kind);
            if old.kind == ObjectKind::Building(BuildingKind::Hut)
                && let Some(claim) = self.hut_claims.remove(&pos)
            {
                // Шалаш снесён/разрушен: жильцы теряют дом и на ближайшем
                // обдумывании ищут новый.
                for id in claim.residents.into_iter().filter(|&id| id != 0) {
                    let Some(mind) = self
                        .entities
                        .get_mut(id)
                        .and_then(|entity| entity.mind.as_mut())
                    else {
                        continue;
                    };
                    if mind.known_hut == Some(pos) {
                        mind.known_hut = None;
                    }
                    if mind.goal == Some(HumanGoal::Hut(pos)) {
                        mind.goal = None;
                    }
                    mind.next_think_tick = 0;
                }
            }
        }
        let (cpos, idx) = split_tile_pos(pos);
        let mut inserted = None;
        {
            let chunk = self.chunk_mut(cpos);
            match obj {
                Some(obj) => {
                    chunk.objects.insert(idx, obj);
                    inserted = Some(obj.kind);
                }
                None => {
                    chunk.objects.remove(&idx);
                }
            }
        }
        if let Some(kind) = inserted {
            self.object_index.insert(pos, kind);
        }
        // Любое изменение объекта (сбор куста/камня, рост, постройка,
        // снос) должно обновить декор и точечный свет. Раньше это делали
        // только команды игрока, из-за чего ИИ-сбор не обновлял картинку.
        self.render_dirty.push(pos);
    }

    /// Перестраивает индекс объектов одним проходом по чанкам. Нужен после
    /// генерации (она пишет слои напрямую) и после загрузки сейва.
    pub fn rebuild_object_index(&mut self) {
        self.object_index.clear();
        let cps = self.chunks_per_side;
        for cy in 0..cps {
            for cx in 0..cps {
                let chunk = &self.chunks[(cy * cps + cx) as usize];
                for (&idx, obj) in chunk.objects.iter() {
                    let pos = super::world::tile_pos(ChunkPos { x: cx, y: cy }, idx);
                    self.object_index.insert(pos, obj.kind);
                }
            }
        }
    }

    /// Ближайший объект указанного вида в радиусе (тайлы).
    pub(crate) fn nearest_object(
        &self,
        center: TilePos,
        radius: i32,
        kind: ObjectKind,
        mut accept: impl FnMut(TilePos) -> bool,
    ) -> Option<TilePos> {
        self.object_index.nearest(center, radius, kind, |pos| {
            self.object_at(pos).is_some_and(|obj| obj.kind == kind) && accept(pos)
        })
    }

    /// Объект на тайле, если есть.
    pub fn object_at(&self, pos: TilePos) -> Option<&WorldObject> {
        let (cpos, idx) = split_tile_pos(pos);
        self.chunk(cpos).objects.get(&idx)
    }

    /// Ставит стек предметов на тайл или убирает его.
    pub fn set_item(&mut self, pos: TilePos, stack: Option<ItemStack>) {
        let (cpos, idx) = split_tile_pos(pos);
        let chunk = self.chunk_mut(cpos);
        match stack {
            Some(s) => {
                chunk.items.insert(idx, s);
            }
            None => {
                chunk.items.remove(&idx);
            }
        }
    }

    /// Предмет на тайле, если есть.
    pub fn item_at(&self, pos: TilePos) -> Option<&ItemStack> {
        let (cpos, idx) = split_tile_pos(pos);
        self.chunk(cpos).items.get(&idx)
    }

    /// Культура на тайле, если есть.
    pub fn crop_at(&self, pos: TilePos) -> Option<&Crop> {
        let (cpos, idx) = split_tile_pos(pos);
        self.chunk(cpos).crops.get(&idx)
    }

    /// Ставит культуру на тайл или убирает её (одна культура на тайл).
    pub fn set_crop(&mut self, pos: TilePos, crop: Option<Crop>) {
        let (cpos, idx) = split_tile_pos(pos);
        let chunk = self.chunk_mut(cpos);
        match crop {
            Some(crop) => {
                chunk.crops.insert(idx, crop);
            }
            None => {
                chunk.crops.remove(&idx);
            }
        }
    }

    /// Контейнер станции на тайле, если есть.
    /// читается UI станций и тестами.
    pub fn container_at(&self, pos: TilePos) -> Option<&Container> {
        let (cpos, idx) = split_tile_pos(pos);
        self.chunk(cpos).containers.get(&idx)
    }

    /// Ставит контейнер станции на тайл или убирает его. Создаётся/удаляется
    /// вместе со станцией-объектом (`set_object_with_container`).
    pub fn set_container(&mut self, pos: TilePos, container: Option<Container>) {
        let (cpos, idx) = split_tile_pos(pos);
        let chunk = self.chunk_mut(cpos);
        match container {
            Some(container) => {
                chunk.containers.insert(idx, container);
            }
            None => {
                chunk.containers.remove(&idx);
            }
        }
    }

    /// Ставит объект и синхронно ведёт его контейнер: у станций контейнер
    /// появляется и удаляется вместе с объектом, у прочих объектов его нет.
    pub fn set_object_with_container(&mut self, pos: TilePos, obj: Option<WorldObject>) {
        let container = obj
            .filter(|o| super::objects::ObjectKind::is_station(o.kind))
            .map(|o| Container::new(o.kind));
        self.set_object(pos, obj);
        self.set_container(pos, container);
    }

    #[cfg(test)]
    pub fn hut_claim(&self, pos: TilePos) -> Option<&HutClaim> {
        self.hut_claims.get(&pos)
    }

    /// Заявленные жители шалаша (0 — свободное место). Копия массива:
    /// окно инспектора обновляется каждый кадр, и ему не нужна ссылка
    /// на карту заявок.
    pub fn hut_residents(&self, pos: TilePos) -> [u64; HUT_CAPACITY] {
        self.hut_claims
            .get(&pos)
            .map_or([0; HUT_CAPACITY], |claim| claim.residents)
        }

    pub fn hut_has_space(&self, pos: TilePos) -> bool {
        self.hut_claims.get(&pos).is_none_or(HutClaim::has_space)
    }

    pub fn hut_is_resident(&self, pos: TilePos, id: u64) -> bool {
        self.hut_claims
            .get(&pos)
            .is_some_and(|claim| claim.is_resident(id))
    }

    /// Привязывает человека к шалашу. Один человек живёт не больше чем в
    /// одном шалаше: переезд освобождает прежнее место, но только если в
    /// новом есть свободная заявка (полный шалаш не выселяет из старого).
    pub fn claim_hut(&mut self, pos: TilePos, id: u64) -> bool {
        if id == 0
            || !self
                .object_at(pos)
                .is_some_and(|obj| obj.kind == ObjectKind::Building(BuildingKind::Hut))
        {
            return false;
        }
        if self
            .hut_claims
            .get(&pos)
            .is_some_and(|claim| claim.is_resident(id))
        {
            return true;
        }
        if !self.hut_has_space(pos) {
            return false;
        }
        self.release_hut_claims(id);
        self.hut_claims.entry(pos).or_default().add(id)
    }

    /// Снимает все заявки человека (смерть, удаление из мира).
    pub fn release_hut_claims(&mut self, id: u64) {
        self.hut_claims.retain(|_, claim| {
            claim.remove(id);
            !claim.is_empty()
        });
    }
}

impl HutClaim {
    pub fn has_space(&self) -> bool {
        self.residents.contains(&0)
    }
    pub fn is_resident(&self, id: u64) -> bool {
        self.residents.contains(&id)
    }
    pub fn add(&mut self, id: u64) -> bool {
        if id == 0 {
            return false;
        }
        if self.is_resident(id) {
            return true;
        }
        let Some(slot) = self.residents.iter_mut().find(|slot| **slot == 0) else {
            return false;
        };
        *slot = id;
        true
    }
    pub fn remove(&mut self, id: u64) {
        for slot in &mut self.residents {
            if *slot == id {
                *slot = 0;
            }
        }
    }
    pub fn is_empty(&self) -> bool {
        self.residents.iter().all(|&id| id == 0)
    }
}

/// Раскладывает мировую позицию тайла на (позиция чанка, линейный индекс в чанке).
/// CHUNK_SIZE — степень двойки (16), поэтому для неотрицательных координат
/// (горячий путь: рендер, ИИ, декор) хватает сдвигов и маски; `div_euclid`
/// остаётся только для отрицательных (луч пикинга за границей мира).
fn split_tile_pos(pos: TilePos) -> (ChunkPos, u8) {
    if pos.x >= 0 && pos.y >= 0 {
        let x = pos.x as u32;
        let y = pos.y as u32;
        let mask = CHUNK_SIZE as u32 - 1;
        let local = ((y & mask) * CHUNK_SIZE as u32 + (x & mask)) as u8;
        let shift = CHUNK_SIZE.trailing_zeros();
        return (
            ChunkPos {
                x: x >> shift,
                y: y >> shift,
            },
            local,
        );
    }
    let cx = pos.x.div_euclid(CHUNK_SIZE as i32) as u32;
    let cy = pos.y.div_euclid(CHUNK_SIZE as i32) as u32;
    let tx = pos.x.rem_euclid(CHUNK_SIZE as i32) as usize;
    let ty = pos.y.rem_euclid(CHUNK_SIZE as i32) as usize;
    (ChunkPos { x: cx, y: cy }, (ty * CHUNK_SIZE + tx) as u8)
}

/// Раскладывает позицию тайла на (чанк, линейный индекс) — публичная
/// обёртка над внутренним разбиением: задачи планировщика адресуются
/// парой «чанк + индекс» (simulation/vegetation.rs).
pub fn split_tile(pos: TilePos) -> (ChunkPos, u8) {
    split_tile_pos(pos)
}

/// Собирает позицию тайла из чанка и линейного индекса — обратная
/// операция к `split_tile`.
pub fn tile_pos(chunk: ChunkPos, local_index: u8) -> TilePos {
    let local = local_index as usize;
    TilePos {
        x: chunk.x as i32 * CHUNK_SIZE as i32 + (local % CHUNK_SIZE) as i32,
        y: chunk.y as i32 * CHUNK_SIZE as i32 + (local / CHUNK_SIZE) as i32,
    }
}