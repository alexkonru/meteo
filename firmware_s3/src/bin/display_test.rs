#![no_std]
#![no_main]

use esp_hal::delay::Delay;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_hal::{clock::CpuClock, init, Blocking, Config as HalConfig};

esp_bootloader_esp_idf::esp_app_desc!();

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

extern "C" {
    fn esp_rom_printf(format: *const u8, ...) -> i32;
}

fn write_cmd(spi: &mut Spi<'_, Blocking>, cs: &mut Output<'_>, dc: &mut Output<'_>, cmd: u8) {
    dc.set_low();
    cs.set_low();
    let _ = spi.write(&[cmd]);
    cs.set_high();
}

fn write_cmd_data(
    spi: &mut Spi<'_, Blocking>,
    cs: &mut Output<'_>,
    dc: &mut Output<'_>,
    cmd: u8,
    data: &[u8],
) {
    write_cmd(spi, cs, dc, cmd);
    dc.set_high();
    cs.set_low();
    let _ = spi.write(data);
    cs.set_high();
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    spi: &mut Spi<'_, Blocking>,
    cs: &mut Output<'_>,
    dc: &mut Output<'_>,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    rgb565: u16,
) {
    let x1 = x + w - 1;
    let y1 = y + h - 1;
    write_cmd_data(
        spi,
        cs,
        dc,
        0x2A,
        &[(x >> 8) as u8, x as u8, (x1 >> 8) as u8, x1 as u8],
    );
    write_cmd_data(
        spi,
        cs,
        dc,
        0x2B,
        &[(y >> 8) as u8, y as u8, (y1 >> 8) as u8, y1 as u8],
    );
    write_cmd(spi, cs, dc, 0x2C);

    let hi = (rgb565 >> 8) as u8;
    let lo = rgb565 as u8;
    let mut row = [0u8; 480 * 2];
    let row_bytes = (w as usize) * 2;
    for chunk in row[..row_bytes].chunks_exact_mut(2) {
        chunk[0] = hi;
        chunk[1] = lo;
    }

    dc.set_high();
    cs.set_low();
    for _ in 0..h {
        let _ = spi.write(&row[..row_bytes]);
    }
    cs.set_high();
}

fn read_xpt2046(spi: &mut Spi<'_, Blocking>, t_cs: &mut Output<'_>) -> (u16, u16) {
    let mut bx = [0xD0u8, 0x00, 0x00];
    let mut by = [0x90u8, 0x00, 0x00];
    t_cs.set_low();
    let _ = spi.transfer(&mut bx);
    let _ = spi.transfer(&mut by);
    t_cs.set_high();
    let x = (((bx[1] as u16) << 8) | (bx[2] as u16)) >> 3;
    let y = (((by[1] as u16) << 8) | (by[2] as u16)) >> 3;
    (x, y)
}

#[esp_hal::main]
fn main() -> ! {
    esp_alloc::heap_allocator!(size: 16 * 1024);
    let peripherals = init(HalConfig::default().with_cpu_clock(CpuClock::max()));
    let delay = Delay::new();

    // Подсветка (GPIO15 -> транзистор Q1 на плате дисплея)
    let _led = Output::new(peripherals.GPIO15, Level::High, OutputConfig::default());

    // Дисплей ST7796S (SPI2)
    let mut cs = Output::new(peripherals.GPIO10, Level::High, OutputConfig::default());
    let mut dc = Output::new(peripherals.GPIO9, Level::High, OutputConfig::default());
    let mut rst = Output::new(peripherals.GPIO21, Level::High, OutputConfig::default());
    let mut spi_disp = Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(20))
            .with_mode(Mode::_0),
    )
    .unwrap()
    .with_sck(peripherals.GPIO12)
    .with_mosi(peripherals.GPIO11);

    // Тачскрин XPT2046 (SPI3)
    let mut t_cs = Output::new(peripherals.GPIO16, Level::High, OutputConfig::default());
    let t_irq = Input::new(
        peripherals.GPIO17,
        InputConfig::default().with_pull(Pull::Up),
    );
    let mut spi_touch = Spi::new(
        peripherals.SPI3,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(1))
            .with_mode(Mode::_0),
    )
    .unwrap()
    .with_sck(peripherals.GPIO7)
    .with_mosi(peripherals.GPIO8)
    .with_miso(peripherals.GPIO13);

    unsafe {
        esp_rom_printf(c"display_test: init ST7796S...\n".as_ptr());
    }

    // Аппаратный сброс
    rst.set_high();
    delay.delay_millis(20);
    rst.set_low();
    delay.delay_millis(20);
    rst.set_high();
    delay.delay_millis(120);

    // Базовая инициализация ST7796S (480x320, альбомная, RGB565)
    write_cmd(&mut spi_disp, &mut cs, &mut dc, 0x01); // SWRESET
    delay.delay_millis(120);
    write_cmd(&mut spi_disp, &mut cs, &mut dc, 0x11); // SLPOUT
    delay.delay_millis(120);
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xF0, &[0xC3]);
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xF0, &[0x96]);
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0x36, &[0x28]); // MADCTL: 480x320 BGR
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0x3A, &[0x55]); // COLMOD: RGB565
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xB4, &[0x01]);
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xB6, &[0x80, 0x02, 0x3B]);
    write_cmd_data(
        &mut spi_disp,
        &mut cs,
        &mut dc,
        0xE8,
        &[0x40, 0x8A, 0x00, 0x00, 0x29, 0x19, 0xA5, 0x33],
    );
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xC1, &[0x06]);
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xC2, &[0xA7]);
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xC5, &[0x18]);
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xF0, &[0x3C]);
    write_cmd_data(&mut spi_disp, &mut cs, &mut dc, 0xF0, &[0x69]);
    write_cmd(&mut spi_disp, &mut cs, &mut dc, 0x20); // INVOFF
    write_cmd(&mut spi_disp, &mut cs, &mut dc, 0x29); // DISPON
    delay.delay_millis(50);

    // Цикл тестовых заливок: красный -> зелёный -> синий -> тёмный фон
    for &(name, color) in &[
        (c"RED\n".as_ptr(), 0xF800u16),
        (c"GREEN\n".as_ptr(), 0x07E0u16),
        (c"BLUE\n".as_ptr(), 0x001Fu16),
    ] {
        unsafe {
            esp_rom_printf(c"fill: %s".as_ptr(), name);
        }
        fill_rect(&mut spi_disp, &mut cs, &mut dc, 0, 0, 480, 320, color);
        delay.delay_millis(1000);
    }

    fill_rect(&mut spi_disp, &mut cs, &mut dc, 0, 0, 480, 320, 0x0000);
    fill_rect(&mut spi_disp, &mut cs, &mut dc, 200, 120, 80, 80, 0xFFE0); // жёлтый квадрат
    unsafe {
        esp_rom_printf(c"display_test: ready, touch the screen!\n".as_ptr());
    }

    let mut toggle = false;
    loop {
        if t_irq.is_low() {
            let (x, y) = read_xpt2046(&mut spi_touch, &mut t_cs);
            toggle = !toggle;
            let box_color = if toggle { 0x07E0 } else { 0xFFE0 };
            fill_rect(&mut spi_disp, &mut cs, &mut dc, 200, 120, 80, 80, box_color);
            unsafe {
                esp_rom_printf(c"touch: raw_x=%u raw_y=%u\n".as_ptr(), x as u32, y as u32);
            }
            delay.delay_millis(150);
        } else {
            delay.delay_millis(20);
        }
    }
}
