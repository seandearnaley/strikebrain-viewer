#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::state) struct Place(u64);

#[derive(Debug, Default)]
pub(in crate::state) struct Places {
    in_order: Vec<Place>,
    made: u64,
}

impl Places {
    pub(super) fn add_last(&mut self) -> Place {
        self.add_at(self.in_order.len())
    }

    pub(super) fn add_before(&mut self, next: Place) -> Place {
        self.add_at(self.position(next))
    }

    pub(super) fn first_of(&self, places: impl Iterator<Item = Place>) -> Option<Place> {
        places.min_by_key(|&place| self.position(place))
    }

    pub(super) fn reorder(&mut self, wanted: &[Place]) {
        let mut wanted_next = wanted.iter();
        for place in &mut self.in_order {
            if wanted.contains(place) {
                *place = *wanted_next.next().expect("each wanted place comes once");
            }
        }
    }

    fn add_at(&mut self, at: usize) -> Place {
        let place = Place(self.made);
        self.made += 1;
        self.in_order.insert(at, place);
        place
    }

    pub(super) fn position(&self, place: Place) -> usize {
        let mut places = self.in_order.iter();
        places
            .position(|&each| each == place)
            .expect("a place is never taken out")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reordering_some_rows_leaves_the_places_between_them() {
        let mut places = Places::default();
        let [a, stepped_aside, b, c] = std::array::from_fn(|_| places.add_last());
        places.reorder(&[c, a, b]);
        assert_eq!(places.in_order, [c, stepped_aside, a, b]);
        let before_b = places.add_before(b);
        assert_eq!(places.in_order, [c, stepped_aside, a, before_b, b]);
        assert_eq!(
            places.first_of([b, stepped_aside].into_iter()),
            Some(stepped_aside)
        );
    }
}
