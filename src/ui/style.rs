//! Палитра Dark Material UI (alpha 0.9) и мелкие фабрики узлов.

use bevy::prelude::*;

// ##################################################

pub const RED: Color = Color::srgba(0.96, 0.24, 0.24, 1.0);

/// Положительный статус в списках (например, «внутри» у жителя шалаша).
pub const GREEN: Color = Color::srgba(0.45, 0.85, 0.36, 0.95);

pub const YELLOW: Color = Color::srgba(0.96, 0.84, 0.32, 1.0);

// ##################################################

/// Фон панелей.
pub const BACKGROUND: Color = Color::srgba(0.13, 0.13, 0.13, 0.90);

/// Поверхность кнопки (обычная).
pub const SURFACE: Color = Color::srgba(0.20, 0.20, 0.20, 0.90);

/// Поверхность кнопки при наведении.
pub const SURFACE_HOVER: Color = Color::srgba(0.30, 0.30, 0.30, 0.90);

/// Активная кнопка (например, выбранная скорость).
pub const SURFACE_ACTIVE: Color = Color::srgba(0.4, 0.6, 0.8, 0.90);

/// Приглушённая (недоступная в текущем режиме) кнопка.
pub const SURFACE_DISABLED: Color = Color::srgba(0.16, 0.16, 0.16, 0.60);

/// Оверлей модального окна.
pub const OVERLAY: Color = Color::srgba(0.0, 0.0, 0.0, 0.75);

/// Кнопка, ожидающая назначения клавиши (захват бинда).
pub const SURFACE_CAPTURE: Color = Color::srgba(0.42, 0.45, 0.52, 0.90);

/// Основной цвет текста.
pub const TEXT: Color = Color::srgba(0.92, 0.92, 0.92, 0.90);

/// Приглушённый текст.
pub const TEXT_DIM: Color = Color::srgba(0.70, 0.70, 0.70, 0.90);

/// Разделительная линия.
pub const BORDER: Color = Color::srgba(0.38, 0.38, 0.38, 0.90);

/// Урон в расширенном тултипе предмета.
pub const STAT_DAMAGE: Color = Color::srgba(0.95, 0.38, 0.34, 0.95);

/// Питательность еды в расширенном тултипе предмета.
pub const STAT_FOOD: Color = Color::srgba(0.45, 0.85, 0.36, 0.95);

/// Скорость атаки в расширенном тултипе предмета.
pub const STAT_ATTACK_SPEED: Color = Color::srgba(0.38, 0.84, 0.88, 0.95);

/// Рейтинг брони в расширенном тултипе предмета.
pub const STAT_ARMOR: Color = Color::srgba(0.68, 0.76, 0.92, 0.95);

/// Подпись о возможности посадки предмета.
pub const PLANTABLE: Color = Color::srgb_u8(0xAA, 0xFF, 0x00);
