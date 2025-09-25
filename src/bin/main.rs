#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]

use core::net::Ipv4Addr;
use core::str::from_utf8;

use defmt::{debug, error, info, warn, println};
use embassy_executor::Spawner;
use embassy_net::{
    new as embassy_net_new, Config, DhcpConfig, Ipv4Cidr, Runner, StackResources, StaticConfigV4,
};
use embassy_net::tcp::{TcpSocket, TcpReader};
use embassy_time::{Duration, Timer};
use enumset::*;
use esp32c3_wifi_server::random::RngWrapper;
use esp_hal::clock::CpuClock;
use esp_hal::timer::systimer::SystemTimer;
use esp_hal::timer::timg::TimerGroup;
use esp_wifi::wifi::{
    wifi_state, AccessPointConfiguration, AuthMethod, Configuration, WifiController, WifiDevice,
    WifiEvent, WifiMode,
};
use esp_wifi::EspWifiController;
use heapless::{String, Vec};
use rand_core::RngCore;
use static_cell::StaticCell;
use {esp_backtrace as _, esp_println as _};
extern crate alloc;

static STACK_RESOURCES: StaticCell<StackResources<3>> = StaticCell::new();
static WIFI_CONTROLLER: StaticCell<EspWifiController<'static>> = StaticCell::new();

// This creates a default app-descriptor required by the esp-idf bootloader.
// For more information see: <https://docs.espressif.com/projects/esp-idf/en/stable/esp32/api-reference/system/app_image_format.html#application-description>
esp_bootloader_esp_idf::esp_app_desc!();

#[esp_hal_embassy::main]
async fn main(spawner: Spawner) {
    // generator version: 0.5.0
    loop {
        worker(spawner).await;
    }
}

async fn worker(spawner: Spawner) {
    let _ = spawner;
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    esp_alloc::heap_allocator!(size: 74 * 1024);

    let timer0 = SystemTimer::new(peripherals.SYSTIMER);
    esp_hal_embassy::init(timer0.alarm0);

    info!("Embassy initialized!");

    let rng = esp_hal::rng::Rng::new(peripherals.RNG);
    let timer1 = TimerGroup::new(peripherals.TIMG0);
    let wifi_init =
        esp_wifi::init(timer1.timer0, rng).expect("Failed to initialize WIFI/BLE controller");
    // esp_wifi::wifi_set_log_verbose(); //todo rm; rm the feature from Cargo.toml too.
    let wifi_controller: &'static mut _ = WIFI_CONTROLLER.init(wifi_init);
    let (mut wifi_controller, esp_wifi_interface) =
        esp_wifi::wifi::new(wifi_controller, peripherals.WIFI)
            .expect("Failed to initialize WIFI controller");

    wifi_controller.set_mode(WifiMode::Sta).unwrap();

    let mut ap_config = AccessPointConfiguration::default();
    ap_config.ssid = "esp_ap".into();
    ap_config.password = "135999000".into();
    ap_config.max_connections = 2;
    ap_config.channel = 3;
    ap_config.secondary_channel = Some(8);
    ap_config.auth_method = AuthMethod::WPA2Personal;

    wifi_controller
        .set_configuration(&Configuration::AccessPoint(ap_config))
        .unwrap();
    wifi_controller.start().unwrap();

    let mut embassy_net_config = embassy_net::Config::default();
    embassy_net_config.ipv4 = embassy_net::ConfigV4::Static(StaticConfigV4 {
        address: Ipv4Cidr::new(
            Ipv4Addr::new(192, 168, 1, 10),
            // Ipv4Addr::new(169, 254, 1, 1),
            16,
        ),
        gateway: None,
        dns_servers: heapless::Vec::new(),
    });

    let seed = RngWrapper::from(rng).next_u64();

    let stack_resources: &'static mut _ = STACK_RESOURCES.init(StackResources::new());
    let (net_stack, net_runner) = embassy_net_new(
        esp_wifi_interface.sta,
        embassy_net_config,
        stack_resources,
        seed,
    );

    spawner.must_spawn(print_wifi_events_executor(wifi_controller));
    spawner.must_spawn(net_task(net_runner));
    net_stack.wait_config_up().await;
    let active_config  = net_stack.config_v4().unwrap();
    // let a = active_config.address;
    info!("net_stack.config_v4: addr:{}", active_config.address);

    // spawner.must_spawn( connection(wifi_controller, String::new(), String::new()));
    //

    let mut rx_buffer = [0; 4096];
    let mut tx_buffer = [0; 4096];
    let mut buf = [0; 4096];

    loop {
        let mut socket = TcpSocket::new(net_stack, &mut rx_buffer, &mut tx_buffer);
        socket.set_timeout(Some(Duration::from_secs(10)));

        // control.gpio_set(0, false).await;
        info!("Listening on TCP:1234...");
        if let Err(e) = socket.accept(1234).await {
            warn!("accept error: {:?}", e);
            continue;
        }

        info!("Received connection from {:?}", socket.remote_endpoint());
        // control.gpio_set(0, true).await;

        loop {
            let n = match socket.read(&mut buf).await {
                Ok(0) => {
                    warn!("read EOF");
                    break;
                }
                Ok(n) => n,
                Err(e) => {
                    warn!("read error: {:?}", e);
                    break;
                }
            };

            info!("rxd {}", from_utf8(&buf[..n]).unwrap());

            // // let a = socket.write_with(f)
            // match socket.write_with(&buf[..n]).await {
            //     Ok(()) => {}
            //     Err(e) => {
            //         warn!("write error: {:?}", e);
            //         break;
            //     }
            // };
        }
    }

    info!("Hello world!");
    loop {
        if net_stack.is_config_up() {
            info!("network: config is up");
        };
        if net_stack.is_link_up() {
            info!("network: link is up");
        }
        Timer::after(Duration::from_secs(5)).await;
    }

    // examples: https://github.com/esp-rs/esp-hal/tree/esp-hal-v1.0.0-rc.0/examples/src/bin
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, WifiDevice<'static>>) {
    loop {
        runner.run().await;
    }
}

#[embassy_executor::task]
async fn print_wifi_events_executor(controller: WifiController<'static>) {
    print_wifi_events(controller).await;
}

// /// Fallible task for WiFi connection
// async fn connection_fallible(
//     mut controller: WifiController<'static>,   //esp_wifi
//     ssid: String<32>,
//     password: String<64>,
// ) -> Result<(), Error> {
//     debug!("Start connection");
//     debug!("Device capabilities: {:?}", controller.capabilities());
//     loop {
//         if wifi_state() == WifiState::StaConnected {
//             // wait until we're no longer connected
//             controller.wait_for_event(WifiEvent::StaDisconnected).await;
//             Timer::after(Duration::from_millis(5000)).await;
//         }

//         if !matches!(controller.is_started(), Ok(true)) {
//             let client_config = Configuration::Client(ClientConfiguration {
//                 ssid: ssid.clone(),
//                 password: password.clone(),
//                 ..Default::default()
//             });
//             controller.set_configuration(&client_config)?;
//             debug!("Starting WiFi controller");
//             controller.start_async().await?;
//             debug!("WiFi controller started");
//         }

//         debug!("Connect to WiFi network");

//         match controller.connect_async().await {
//             Ok(()) => {
//                 debug!("Connected to WiFi network");

//                 debug!("Wait for request to stop wifi");
//                 // STOP_WIFI_SIGNAL.wait().await;
//                 info!("Received signal to stop wifi");
//                 controller.stop_async().await?;
//                 break;
//             }
//             Err(error) => {
//                 error!("Failed to connect to WiFi network: {error:?}");
//                 Timer::after(Duration::from_millis(5000)).await;
//             }
//         }
//     }

//     info!("Leave connection task");
//     Ok(())
// }

async fn print_wifi_events(
    mut wifi_controller: WifiController<'static>,
) {
    println!("print_wifi_events begin");
    let events: EnumSet<WifiEvent> = EnumSet::all();
    loop {
        let e = wifi_controller.wait_for_events(events, true).await;
        info!("events: {:?}", e);
        Timer::after(Duration::from_secs(1)).await;
    }
}

/* /// Error within WiFi connection
#[derive(Debug)]
pub enum Error {
    /// Error during WiFi initialization
    WifiInitialization(#[expect(unused, reason = "Never read directly")] WifiInitializationError),

    /// Error during WiFi operation
    Wifi(#[expect(unused, reason = "Never read directly")] EspWifiError),
}

impl From<WifiInitializationError> for Error {
    fn from(error: WifiInitializationError) -> Self {
        Self::WifiInitialization(error)
    }
}

impl From<EspWifiError> for Error {
    fn from(error: EspWifiError) -> Self {
        Self::Wifi(error)
    }
} */
