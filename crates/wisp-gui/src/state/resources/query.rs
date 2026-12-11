use std::cmp::Ordering;

pub trait Column: Copy + Eq + Default + 'static {
    fn from_index(index: usize) -> Option<Self>;
    fn index(self) -> usize;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NameColumn {
    #[default]
    Name,
}

impl Column for NameColumn {
    fn from_index(index: usize) -> Option<Self> {
        (index == 0).then_some(Self::Name)
    }

    fn index(self) -> usize {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContainerColumn {
    #[default]
    Name,
    Image,
    State,
    Ports,
    Created,
}

impl Column for ContainerColumn {
    fn from_index(index: usize) -> Option<Self> {
        [
            Self::Name,
            Self::Image,
            Self::State,
            Self::Ports,
            Self::Created,
        ]
        .get(index)
        .copied()
    }

    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageColumn {
    #[default]
    Repository,
    Tag,
    Id,
    InUse,
    Created,
    Size,
}

impl Column for ImageColumn {
    fn from_index(index: usize) -> Option<Self> {
        [
            Self::Repository,
            Self::Tag,
            Self::Id,
            Self::InUse,
            Self::Created,
            Self::Size,
        ]
        .get(index)
        .copied()
    }

    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VolumeColumn {
    #[default]
    Name,
    Driver,
    InUse,
    Size,
    Project,
}

impl Column for VolumeColumn {
    fn from_index(index: usize) -> Option<Self> {
        [
            Self::Name,
            Self::Driver,
            Self::InUse,
            Self::Size,
            Self::Project,
        ]
        .get(index)
        .copied()
    }

    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkColumn {
    #[default]
    Name,
    Driver,
    Scope,
    Subnet,
    Project,
}

impl Column for NetworkColumn {
    fn from_index(index: usize) -> Option<Self> {
        [
            Self::Name,
            Self::Driver,
            Self::Scope,
            Self::Subnet,
            Self::Project,
        ]
        .get(index)
        .copied()
    }

    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sort<C> {
    pub column: C,
    pub ascending: bool,
}

impl<C: Column> Default for Sort<C> {
    fn default() -> Self {
        Self {
            column: C::default(),
            ascending: true,
        }
    }
}

impl<C: Column> Sort<C> {
    pub fn apply(self, ordering: Ordering) -> Ordering {
        if self.ascending {
            ordering
        } else {
            ordering.reverse()
        }
    }
}

/// What the user filters on: a search text, whether rows hidden by default show (stopped
/// containers, dangling images), and whether rows are grouped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    pub search: String,
    pub show_all: bool,
    pub grouped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListQuery<C> {
    pub needle: String,
    pub show_all: bool,
    pub grouped: bool,
    pub sort: Sort<C>,
}

impl<C: Column> ListQuery<C> {
    pub fn new(show_all: bool) -> Self {
        Self {
            needle: String::new(),
            show_all,
            grouped: false,
            sort: Sort::default(),
        }
    }

    pub fn filter(&self) -> Filter {
        Filter {
            search: self.needle.clone(),
            show_all: self.show_all,
            grouped: self.grouped,
        }
    }

    pub fn set_filter(&mut self, filter: &Filter) {
        self.needle = filter.search.trim().to_lowercase();
        self.show_all = filter.show_all;
        self.grouped = filter.grouped;
    }

    /// A click on a column header: the same column flips the direction, another starts ascending.
    pub fn sort_by(&mut self, column: C) {
        self.sort = if self.sort.column == column {
            Sort {
                column,
                ascending: !self.sort.ascending,
            }
        } else {
            Sort {
                column,
                ascending: true,
            }
        };
    }
}

pub fn contains(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorting_the_same_column_flips_the_direction() {
        let mut query = ListQuery::<ContainerColumn>::new(true);
        assert_eq!(query.sort, Sort::default());
        query.sort_by(ContainerColumn::Name);
        assert!(!query.sort.ascending);
        query.sort_by(ContainerColumn::Created);
        assert_eq!(
            query.sort,
            Sort {
                column: ContainerColumn::Created,
                ascending: true,
            },
        );
    }

    #[test]
    fn columns_round_trip_through_their_index() {
        for index in 0..6 {
            let column = ImageColumn::from_index(index).unwrap();
            assert_eq!(column.index(), index);
        }
        assert_eq!(ImageColumn::from_index(6), None);
        assert_eq!(
            ContainerColumn::from_index(4),
            Some(ContainerColumn::Created),
        );
    }

    #[test]
    fn the_search_is_trimmed_and_case_insensitive() {
        let mut query = ListQuery::<NameColumn>::new(false);
        query.set_filter(&Filter {
            search: "  Web ".to_owned(),
            show_all: true,
            grouped: false,
        });
        assert_eq!(query.needle, "web");
        assert!(contains("Shop-WEB-1", &query.needle));
    }
}
