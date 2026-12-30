# Raspberry Pi Pico 2W — ROS2 pub over Wifi

Based on https://github.com/Baker-link-Lab 

Copy the `config.json.example` file to `config.json`, then edit the Zenoh router's IP address, as well as the Wi-Fi network name (SSID) and password.

First, start the Zenoh router:

```sh
ZENOH_CONFIG_OVERRIDE=listen/endpoints=["tcp/0.0.0.0:7447"] ros2 run rmw_zenoh_cpp rmw_zenohd
```

Then, compile and run:

```sh
cd zenoh_ros2_rp235x
cargo run --release
```

To verify

```sh
ros2 topic echo /pico2w/status
```