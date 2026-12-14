//! Описание тайла и его ресурсов.

/// Вид тайла. Значения — стабильные идентификаторы (repr(u8)),
/// чтобы позже использовать в сохранениях и при обмене с рендером.
/// Новые варианты добавляются только в конец, чтобы не сдвигать
/// значения существующих (правило то же, что у `ResourceKind`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum TileType {
    Empty = 0,
    Water,
    Sand,
    Dirt,
    Grass,
    ForestGrass,
    Stone,
    Clay,
    Farmland,
    /// Глубокая вода: середина морей и глубокие озёра.
    DeepWater,
    /// Океан: самые глубокие воды у границ карты; в озёрах не встречается.
    Ocean,
    /// Гора: высокий рельеф над камнем.
    Mountain,
    /// Мох: пятнами в лесу на уровне лесной травы.
    Moss,
    /// Грязь.
    Mud,
    /// Подзол.
    Podzol,
    /// Гравий: русла рек, высокие берега и осыпи.
    Gravel,
    /// Лёд.
    Ice,
    /// Река: вода с наклонной поверхностью русла (в отличие от озёр/моря).
    River,
    /// Лава.
    Lava,
    /// Булыжник.
    Cobblestone,
}

impl TileType {
    /// Вид тайла по стабильному значению u8 (сохранения, обмен с рендером).
    pub fn from_discriminant(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Empty),
            1 => Some(Self::Water),
            2 => Some(Self::Sand),
            3 => Some(Self::Dirt),
            4 => Some(Self::Grass),
            5 => Some(Self::ForestGrass),
            6 => Some(Self::Stone),
            7 => Some(Self::Clay),
            8 => Some(Self::Farmland),
            9 => Some(Self::DeepWater),
            10 => Some(Self::Ocean),
            11 => Some(Self::Mountain),
            12 => Some(Self::Moss),
            13 => Some(Self::Mud),
            14 => Some(Self::Podzol),
            15 => Some(Self::Gravel),
            16 => Some(Self::Ice),
            17 => Some(Self::River),
            18 => Some(Self::Lava),
            19 => Some(Self::Cobblestone),
            _ => None,
        }
    }

    /// Водный ли тайл (любая глубина, включая лёд и реку).
    pub fn is_water(self) -> bool {
        matches!(
            self,
            TileType::Water
            | TileType::DeepWater
            | TileType::Ocean
            | TileType::Ice
            | TileType::River
        )
    }

    /// Глубокая вода (океан и глубокие озёра). Проходима вплавь, но ИИ
    /// и выбор целей её избегают.
    pub fn is_deep_water(self) -> bool {
        matches!(self, TileType::DeepWater | TileType::Ocean)
    }

    /// Число непустых видов тайлов (без `Empty`). Выводится из
    /// `from_discriminant`, поэтому новый вид не требует правки счётчика
    /// в рендере — только своего пути в `texture_path`.
    pub fn non_empty_count() -> usize {
        let mut count = 0;
        // Дискриминант непустых видов начинается с 1 и не выходит за u8.
        while count < u8::MAX as usize {
            if Self::from_discriminant((count + 1) as u8).is_none() {
                break;
            }
            count += 1;
        }
        count
    }
}

/// Вид ресурса, лежащего в тайле.
/// Варианты — стабильные идентификаторы (repr(u8)); новые добавляются
/// только в конец, чтобы не сдвигать значения существующих.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum ResourceKind {
    None = 0,
    Copper,
    Clay,
    /// Дерево из тайла лесной травы; появится с добычей дерева.
    #[allow(dead_code)]
    Wood,
    /// Камень, откалываемый от валунов.
    Stone,
    /// Палка (из кустов, побочно из деревьев).
    Stick,
}

impl ResourceKind {
    /// Вид ресурса по стабильному значению u8 (сохранения).
    pub fn from_discriminant(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::None),
            1 => Some(Self::Copper),
            2 => Some(Self::Clay),
            3 => Some(Self::Wood),
            4 => Some(Self::Stone),
            5 => Some(Self::Stick),
            _ => None,
        }
    }
}
