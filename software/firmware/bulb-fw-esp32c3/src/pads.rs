//! Turns the pin numbers in [`bulb_core::hardware::pins`] into `esp-hal` pin types.
//!
//! `bulb-fw-pcb` tests those numbers against the board, so a pin that differs from the board
//! either fails that test or does not compile.

use esp_hal::peripherals;

/// The pin called `IO{N}` on the module.
pub type Io<'d, const N: u8> = <() as Pad<N>>::Gpio<'d>;

pub trait Pad<const N: u8> {
    type Gpio<'d>;
}

macro_rules! pads {
    ($($number:literal $gpio:ident)*) => {
        $(impl Pad<$number> for () {
            type Gpio<'d> = peripherals::$gpio<'d>;
        })*
    };
}

pads!(0 GPIO0 1 GPIO1 2 GPIO2 3 GPIO3 4 GPIO4 5 GPIO5 6 GPIO6 7 GPIO7 8 GPIO8 9 GPIO9 10 GPIO10);
pads!(18 GPIO18 19 GPIO19 20 GPIO20 21 GPIO21);
