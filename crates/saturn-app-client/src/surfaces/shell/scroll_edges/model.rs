#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edges {
    pub top: bool,
    pub bottom: bool,
}

#[cfg(any(target_arch = "wasm32", test))]
impl Edges {
    pub fn measured(top: f64, visible: f64, content: f64) -> Self {
        let overflow = visible > 0. && content > visible + 0.5;
        Self {
            top: overflow && top > 0.5,
            bottom: overflow && top + visible < content - 0.5,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fades_only_the_actual_overflow_boundary() {
        assert_eq!(
            Edges::measured(0., 96., 300.),
            Edges {
                top: false,
                bottom: true
            }
        );
        assert_eq!(
            Edges::measured(30., 96., 300.),
            Edges {
                top: true,
                bottom: true
            }
        );
        assert_eq!(
            Edges::measured(204., 96., 300.),
            Edges {
                top: true,
                bottom: false
            }
        );
        assert_eq!(
            Edges::measured(400., 96., 300.),
            Edges {
                top: true,
                bottom: false
            }
        );
        assert_eq!(Edges::measured(0., 96., 96.), Edges::default());
        assert_eq!(Edges::measured(0., 96., 48.), Edges::default());
        assert_eq!(Edges::measured(0., 0., 300.), Edges::default());
    }

    #[test]
    fn resize_content_removal_and_fractional_boundaries_clear_the_fade() {
        assert_eq!(Edges::measured(0., 300., 300.), Edges::default());
        assert_eq!(Edges::measured(0., 96., 96.25), Edges::default());
        assert_eq!(
            Edges::measured(0.25, 96., 300.),
            Edges {
                top: false,
                bottom: true
            }
        );
        assert_eq!(
            Edges::measured(203.75, 96., 300.),
            Edges {
                top: true,
                bottom: false
            }
        );
    }
}
