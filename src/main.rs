#![no_std]
#![no_main]

mod config;

use config::AppConfig;
use defmt::*;
use defmt_rtt as _;
use embassy_executor::Spawner;
use embassy_net::{Stack, StackStorage, StaticPool};
use embassy_rp::clocks::RoscRng;
use cyw43::{JoinOptions, aligned_bytes};
use cyw43_pio::{RM2_CLOCK_DIVIDER, PioSpi};
use embassy_rp::adc::{Adc, Channel, Config as AdcConfig};
use embassy_rp::gpio::{Level, Output};
use embassy_rp::pio::{InterruptHandler, Pio};
use embassy_rp::{
    bind_interrupts, dma,
    peripherals::{ADC, ADC_TEMP_SENSOR, DMA_CH0, DMA_CH1, PIO0},
    Peri,
};
use embassy_time::{with_timeout, Duration, Timer};
use heapless::String;
use panic_probe as _;
use serde::{Deserialize, Serialize};
use static_cell::{ConstStaticCell, StaticCell};
use zenoh_ros2_nostd::cdr::cdr_cap_for_string;
use zenoh_ros2_nostd::prelude::*;

bind_interrupts!(struct Irqs {
    PIO0_IRQ_0 => InterruptHandler<PIO0>;
    DMA_IRQ_0 => dma::InterruptHandler<DMA_CH0>, dma::InterruptHandler<DMA_CH1>;
    ADC_IRQ_FIFO => embassy_rp::adc::InterruptHandler;
});

const STATUS_TOPIC: TopicKeyExpr = msg::std_msgs::String::topic(0, "pico2w/status");
const TEMP_TOPIC: TopicKeyExpr = msg::std_msgs::Float32Type::topic(0, "pico2w/cpu_temp");
const ADC_RAW_TOPIC: TopicKeyExpr = msg::std_msgs::Int32Type::topic(0, "pico2w/cpu_temp_raw");
const ROSOUT_TOPIC: TopicKeyExpr = msg::rcl_interfaces::LogType::ROSOUT;
const CDR_BUF_CAP: usize = cdr_cap_for_string(128);

#[derive(Serialize, Deserialize, Debug)]
struct StringMsg {
    data: String<128>,
}

static STATUS_PUB: Publisher<StringMsg, CDR_BUF_CAP, 4> = Publisher::new(STATUS_TOPIC);
static STATUS_SUB: Subscription<StringMsg, CDR_BUF_CAP, 4> = Subscription::new();
static TEMP_PUB: Publisher<msg::std_msgs::Float32Msg, 8, 4> = Publisher::new(TEMP_TOPIC);
static ADC_RAW_PUB: Publisher<msg::std_msgs::Int32Msg, 8, 4> = Publisher::new(ADC_RAW_TOPIC);
static ROSOUT_SUB: Subscription<msg::rcl_interfaces::Log, { msg::rcl_interfaces::LOG_CDR_CAP }, 4> =
    Subscription::new();

#[embassy_executor::main(executor = "embassy_rp::executor::Executor", entry = "cortex_m_rt::entry")]
async fn main(spawner: Spawner) {
    let p = embassy_rp::init(Default::default());
    let mut rng = RoscRng;
    
    let fw = aligned_bytes!("../cyw43-firmware/43439A0.bin");
    let clm = aligned_bytes!("../cyw43-firmware/43439A0_clm.bin");
    let nvram = cyw43::nvram_bytes!("../cyw43-firmware/nvram_rp2040.txt");

    let pwr = Output::new(p.PIN_23, Level::Low);
    let cs = Output::new(p.PIN_25, Level::High);
    let mut pio = Pio::new(p.PIO0, Irqs);
    let spi = PioSpi::new(
        &mut pio.common,
        pio.sm0,
        // SPI communication won't work if the speed is too high, so we use a divider larger than `DEFAULT_CLOCK_DIVIDER`.
        // See: https://github.com/embassy-rs/embassy/issues/3960.
        RM2_CLOCK_DIVIDER,  
        pio.irq0,
        cs,
        p.PIN_24,
        p.PIN_29,
        dma::Channel::new(p.DMA_CH0, Irqs),
        dma::Channel::new(p.DMA_CH1, Irqs),
    );

    static STATE: ConstStaticCell<cyw43::State> = ConstStaticCell::new(cyw43::State::new());
    let state = STATE.take();
    let (net_device, mut control, runner) = cyw43::new(state, pwr, spi, fw, nvram).await;
    spawner.spawn(unwrap!(cyw43_task(runner)));

    control.init(clm, cyw43::Config::default()).await;
    control
        .set_power_management(cyw43::PowerManagementMode::PowerSave)
        .await;

    // Generate random seed
    let seed = rng.next_u64();

    // Init network stack
    static STACK: StaticCell<StackStorage> = StaticCell::new();
    // cyw43 receives each frame with its bus headers straight into these buffers.
    static POOL: ConstStaticCell<StaticPool<{ cyw43::RX_BUF_SIZE }, 16, { cyw43::RX_BUF_ALIGN }>> =
        ConstStaticCell::new(StaticPool::new());
    let (stack, runner) = embassy_net::Stack::new(STACK.init(StackStorage::new()), POOL.take(), seed);

    // Add the network interface to the stack.
    static DEVICE: StaticCell<cyw43::NetDriver<'static>> = StaticCell::new();
    let iface = unwrap!(stack.add_iface_borrowed(DEVICE.init(net_device)));
    unwrap!(iface.set_dhcpv4(Some(Default::default())));

    spawner.spawn(unwrap!(net_task(runner)));

    let cfg = AppConfig::new();

    while let Err(err) = control
        .join(cfg.wifi_ssid.into(), JoinOptions::new(cfg.wifi_password.as_bytes()))
        .await
    {
        info!("join failed: {:?}", err);
    }

    info!("waiting for link...");
    iface.wait_link_up().await;

    info!("waiting for DHCP...");
    iface.wait_config_up().await;

    // And now we can use it!
    info!("Stack is up!");

    if let Some(ip_cfg) = iface.dhcpv4_lease() {
        let addr = ip_cfg.address.address().octets(); 
        let gw = ip_cfg.router.map(|g| g.octets()).unwrap_or([0, 0, 0, 0]);
        info!(
            "[net] DHCP OK — IP {}.{}.{}.{} GW {}.{}.{}.{}",
            addr[0], addr[1], addr[2], addr[3], gw[0], gw[1], gw[2], gw[3],
        );
    }
    
    spawner.spawn(zenoh_task(stack).unwrap());
    spawner.spawn(app_task(p.ADC, p.ADC_TEMP_SENSOR).unwrap());
}

#[embassy_executor::task]
async fn cyw43_task(
    runner: cyw43::Runner<'static, cyw43::SpiBus<Output<'static>, PioSpi<'static, PIO0, 0>>, cyw43::Cyw43439>,
) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static>) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn zenoh_task(stack: Stack<'static>) {
    static TCP_RX: StaticCell<[u8; 4096]> = StaticCell::new();
    static TCP_TX: StaticCell<[u8; 4096]> = StaticCell::new();

    let cfg = AppConfig::new();
    let mut reconnect = ReconnectPolicy::default_policy();
    let tcp_rx = TCP_RX.init([0u8; 4096]);
    let tcp_tx = TCP_TX.init([0u8; 4096]);

    let router_ep = cfg.zenoh.router_endpoint();
    info!(
        "[net] router target = {}.{}.{}.{}:{}",
        cfg.zenoh.router_ip[0],
        cfg.zenoh.router_ip[1],
        cfg.zenoh.router_ip[2],
        cfg.zenoh.router_ip[3],
        cfg.zenoh.router_port,
    );

    loop {
        // let mut socket = unwrap!(TcpSocket::new(stack, tcp_rx, tcp_tx));
        let mut socket = unwrap!(embassy_net::tcp::TcpSocket::new(stack, tcp_rx, tcp_tx));

        match with_timeout(Duration::from_secs(10), socket.connect(router_ep)).await {
            Ok(Ok(())) => info!("[zenoh] connected"),
            Ok(Err(e)) => {
                match e {
                    embassy_net::tcp::ConnectError::InvalidState => {
                        error!("[zenoh] connect failed: InvalidState")
                    }
                    embassy_net::tcp::ConnectError::ConnectionReset => {
                        error!("[zenoh] connect failed: ConnectionReset (RST)")
                    }
                    embassy_net::tcp::ConnectError::TimedOut => {
                        error!("[zenoh] connect failed: TimedOut")
                    }
                    embassy_net::tcp::ConnectError::InUse => {
                        error!("[zenoh] connect failed: InUse")
                    }
                    embassy_net::tcp::ConnectError::NoFreePorts => {
                        error!("[zenoh] connect failed: NoFreePorts")
                    }
                    embassy_net::tcp::ConnectError::Unaddressable => {
                        error!("[zenoh] connect failed: Unaddressable")
                    }
                }
                reconnect.wait_and_advance().await;
                continue;
            }
            Err(_) => {
                warn!("[zenoh] connect timeout — is router reachable?");
                reconnect.wait_and_advance().await;
                continue;
            }
        }

        let mut node = match NodeBuilder::new("pico2w")
            .zid(cfg.zenoh.session.zid)
            .domain_id(cfg.zenoh.session.domain_id)
            .build(socket)
            .await
        {
            Ok(n) => n,
            Err(e) => {
                error!("[zenoh] handshake failed: {}", e);
                reconnect.wait_and_advance().await;
                continue;
            }
        };

        if let Err(e) = node.create_publisher(&STATUS_PUB).await {
            error!("[zenoh] publisher reg failed: {}", e);
            reconnect.wait_and_advance().await;
            continue;
        }

        if let Err(e) = node.create_publisher(&TEMP_PUB).await {
            error!("[zenoh] publisher reg failed: {}", e);
            reconnect.wait_and_advance().await;
            continue;
        }

        if let Err(e) = node.create_publisher(&ADC_RAW_PUB).await {
            error!("[zenoh] publisher reg failed: {}", e);
            reconnect.wait_and_advance().await;
            continue;
        }

        STATUS_SUB.clear();

        if let Err(e) = node.create_subscription(STATUS_TOPIC, &STATUS_SUB).await {
            error!("[zenoh] subscribe failed: {}", e);
            reconnect.wait_and_advance().await;
            continue;
        }

        ROSOUT_SUB.clear();

        if let Err(e) = node.create_subscription(ROSOUT_TOPIC, &ROSOUT_SUB).await {
            error!("[zenoh] rosout subscribe failed: {}", e);
            reconnect.wait_and_advance().await;
            continue;
        }

        info!("[zenoh] node ready");
        node.spin_and_backoff(&mut reconnect).await;
        warn!("[zenoh] disconnected, reconnecting...");
    }
}

#[embassy_executor::task]
async fn app_task(adc_peri: Peri<'static, ADC>, temp_sensor_peri: Peri<'static, ADC_TEMP_SENSOR>) {
    let mut adc = Adc::new(adc_peri, Irqs, AdcConfig::default());
    let mut temp_ch = Channel::new_temp_sensor(temp_sensor_peri);
    let mut counter: u32 = 0;
    loop {
        let mut data: String<128> = String::new();
        let _ = core::fmt::write(
            &mut data,
            core::format_args!("pico2w heartbeat count={}", counter),
        );
        counter += 1;

        if let Err(e) = STATUS_PUB.send(&StringMsg { data }).await {
            error!("[app] status publish error: {}", e);
        }

        // Read RP2040 internal temperature sensor (ADC channel 4).
        // Formula: T(°C) = 27 - (V_adc - 0.706) / 0.001721, V_adc = raw * 3.3 / 4096
        let raw = adc.read(&mut temp_ch).await.unwrap_or(0);
        let temp_c = 27.0f32 - (raw as f32 * 3.3 / 4096.0 - 0.706) / 0.001721;

        if let Err(e) = TEMP_PUB
            .send(&msg::std_msgs::Float32Msg { data: temp_c })
            .await
        {
            error!("[app] cpu_temp publish error: {}", e);
        }

        if let Err(e) = ADC_RAW_PUB
            .send(&msg::std_msgs::Int32Msg { data: raw as i32 })
            .await
        {
            error!("[app] cpu_temp_raw publish error: {}", e);
        }

        info!("[app] cpu_temp={} raw={}", temp_c, raw);

        while let Some(result) = STATUS_SUB.try_recv() {
            match result {
                Ok(m) => info!("[app] /pico2w/status: {=str}", m.data.as_str()),
                Err(e) => warn!("[app] status deserialize error: {}", e),
            }
        }

        while let Some(result) = ROSOUT_SUB.try_recv() {
            match result {
                Ok(m) => info!("[rosout] [{=str}] {=str}", m.name.as_str(), m.msg.as_str()),
                Err(e) => warn!("[app] rosout deserialize error: {}", e),
            }
        }

        Timer::after(Duration::from_secs(5)).await;
    }
}
