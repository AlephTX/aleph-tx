mod cli;
mod gates;
mod gates_wave2;
mod pegs_integration;
mod risk;
pub(super) mod seq;
mod shadow;

use crate::strategy::arcus_xyz_basis::ArcusXyzBasisConfig;

pub(super) fn example_cfg() -> ArcusXyzBasisConfig {
    toml::from_str(include_str!(
        "../../../../../config.arcus_xyz_basis.example.toml"
    ))
    .unwrap()
}
