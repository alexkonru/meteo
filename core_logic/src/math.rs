#[allow(dead_code)]
pub(crate) trait FloatMath {
    fn exp(self) -> Self;
    fn ln(self) -> Self;
    fn powf(self, exponent: Self) -> Self;
    fn powi(self, exponent: i32) -> Self;
    fn round(self) -> Self;
    fn cos(self) -> Self;
    fn sin(self) -> Self;
    fn sqrt(self) -> Self;
}

impl FloatMath for f32 {
    fn exp(self) -> Self {
        libm::expf(self)
    }

    fn ln(self) -> Self {
        libm::logf(self)
    }

    fn powf(self, exponent: Self) -> Self {
        libm::powf(self, exponent)
    }

    fn powi(self, exponent: i32) -> Self {
        libm::powf(self, exponent as f32)
    }

    fn round(self) -> Self {
        libm::roundf(self)
    }

    fn cos(self) -> Self {
        libm::cosf(self)
    }

    fn sin(self) -> Self {
        libm::sinf(self)
    }

    fn sqrt(self) -> Self {
        libm::sqrtf(self)
    }
}
