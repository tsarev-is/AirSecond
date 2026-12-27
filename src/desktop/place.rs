//! Remembers where a screen was by its neighbour, so that the place survives
//! changes of resolution and scale.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Area {
    fn right(&self) -> i32 {
        self.x + self.width
    }

    fn bottom(&self) -> i32 {
        self.y + self.height
    }

    fn overlaps(&self, other: &Area) -> bool {
        self.x < other.right() && other.x < self.right() && self.y < other.bottom() && other.y < self.bottom()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// Name of the neighbouring screen.
    pub beside: String,
    pub side: Side,
    /// Distance between the top or left edges of the two.
    pub offset: i32,
}

/// The neighbour that shares the longest edge.
pub fn describe(ours: Area, others: &[(String, Area)]) -> Option<Place> {
    // Fractional scales leave gaps of a pixel.
    let touch = |a: i32, b: i32| (a - b).abs() <= 2;
    let mut best: Option<(i32, Place)> = None;
    for (name, other) in others {
        let vertical = ours.bottom().min(other.bottom()) - ours.y.max(other.y);
        let horizontal = ours.right().min(other.right()) - ours.x.max(other.x);
        for (side, touching, shared, offset) in [
            (Side::Left, touch(ours.right(), other.x), vertical, ours.y - other.y),
            (Side::Right, touch(ours.x, other.right()), vertical, ours.y - other.y),
            (Side::Above, touch(ours.bottom(), other.y), horizontal, ours.x - other.x),
            (Side::Below, touch(ours.y, other.bottom()), horizontal, ours.x - other.x),
        ] {
            if touching && shared > 0 && best.as_ref().is_none_or(|(length, _)| shared > *length) {
                best = Some((shared, Place { beside: name.clone(), side, offset }));
            }
        }
    }
    best.map(|(_, place)| place)
}

/// Positions for a screen of the given size and for the others, which keep
/// their arrangement. Without a usable place it goes to the right.
pub fn arrange(size: (i32, i32), others: &[(String, Area)], place: Option<&Place>) -> ((i32, i32), Vec<(i32, i32)>) {
    let (width, height) = size;
    let beside = place.and_then(|place| {
        let (_, other) = others.iter().find(|(name, _)| *name == place.beside)?;
        // Smaller than before, the screen could lose contact.
        let along = |length: i32, other: i32| place.offset.clamp(1 - length, other - 1);
        let (x, y) = match place.side {
            Side::Left => (other.x - width, other.y + along(height, other.height)),
            Side::Right => (other.right(), other.y + along(height, other.height)),
            Side::Above => (other.x + along(width, other.width), other.y - height),
            Side::Below => (other.x + along(width, other.width), other.bottom()),
        };
        let ours = Area { x, y, width, height };
        (!others.iter().any(|(_, other)| other.overlaps(&ours))).then_some(ours)
    });
    let ours = beside.unwrap_or_else(|| {
        let last = others.iter().map(|(_, area)| area).max_by_key(|area| area.right());
        let (x, y) = last.map_or((0, 0), |area| (area.right(), area.y));
        Area { x, y, width, height }
    });
    let all = || others.iter().map(|(_, area)| *area).chain([ours]);
    let left = all().map(|area| area.x).min().unwrap_or_default();
    let top = all().map(|area| area.y).min().unwrap_or_default();
    ((ours.x - left, ours.y - top), others.iter().map(|(_, area)| (area.x - left, area.y - top)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, y: i32, width: i32, height: i32) -> Area {
        Area { x, y, width, height }
    }

    fn laptop_and_portrait() -> Vec<(String, Area)> {
        vec![("eDP-1".into(), area(0, 0, 2134, 1334)), ("DP-1".into(), area(2134, 105, 1334, 2134))]
    }

    #[test]
    fn a_new_screen_goes_to_the_right() {
        let (ours, others) = arrange((1920, 1080), &laptop_and_portrait(), None);
        assert_eq!(ours, (3468, 105));
        assert_eq!(others, [(0, 0), (2134, 105)]);
        assert_eq!(arrange((1920, 1080), &[], None).0, (0, 0));
    }

    #[test]
    fn a_wider_screen_on_the_left_pushes_the_others() {
        let mut others = laptop_and_portrait();
        for (_, area) in &mut others {
            area.x += 1920;
        }
        let place = describe(area(0, 127, 1920, 1080), &others).unwrap();
        assert_eq!(place, Place { beside: "eDP-1".into(), side: Side::Left, offset: 127 });
        let (ours, others) = arrange((3072, 1728), &others, Some(&place));
        assert_eq!(ours, (0, 127));
        assert_eq!(others, [(3072, 0), (5206, 105)]);
    }

    #[test]
    fn a_nook_next_to_a_tall_screen_is_remembered() {
        let place = describe(area(214, 1334, 1920, 1080), &laptop_and_portrait()).unwrap();
        assert_eq!((place.side, place.offset), (Side::Below, 214));
        // Too wide for the nook now.
        let (ours, _) = arrange((3072, 1728), &laptop_and_portrait(), Some(&place));
        assert_eq!(ours, (3468, 105));
    }

    #[test]
    fn unknown_neighbours_and_lost_contact_are_handled() {
        let place = Place { beside: "HDMI-1".into(), side: Side::Left, offset: 0 };
        assert_eq!(arrange((1920, 1080), &laptop_and_portrait(), Some(&place)).0, (3468, 105));
        let place = Place { beside: "eDP-1".into(), side: Side::Left, offset: -2000 };
        let (ours, others) = arrange((1280, 720), &laptop_and_portrait(), Some(&place));
        assert_eq!((ours, others[0]), ((0, 0), (1280, 719)));
    }
}
