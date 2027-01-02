# Every device entity the house configuration uses, under the ID Home Assistant gives it when its
# integration is added. If one comes up under another ID, change it here and nowhere else.
let
  goodwe = name: "sensor.goodwe_${name}";
in {
  # Advantage Air
  ac = "climate.ac";
  ac-zone = "select.ac_myzone";
  ac-zones = [ "climate.ac_living" "climate.ac_master_suite" "climate.ac_bed_2" "climate.ac_bed_3" "climate.ac_bed_4" ];
  ac-temperatures = [
    "sensor.ac_living_temperature"
    "sensor.ac_master_suite_temperature"
    "sensor.ac_bed_2_temperature"
    "sensor.ac_bed_3_temperature"
    "sensor.ac_bed_4_temperature"
  ];

  # Tuya
  front-light = "light.front_light";
  heater = "climate.panel_heater";
  lounge-light = "switch.lounge_light_socket_1";

  # Zigbee, once the devices are named "Front motion sensor" and "Garage door sensor"
  front-motion = "binary_sensor.front_motion_sensor";
  front-motion-battery = "sensor.front_motion_sensor_battery";
  front-illuminance = "sensor.front_motion_sensor_illuminance";
  garage-door = "binary_sensor.garage_door_sensor";
  garage-door-battery = "sensor.garage_door_sensor_battery";

  # GoodWe inverter and battery
  pv-power = goodwe "pv_power";
  grid-power = goodwe "active_power";
  load = goodwe "load";
  consumption = goodwe "house_consumption";
  battery-power = goodwe "battery_power";
  battery-soc = goodwe "battery_state_of_charge";
  battery-temperature = goodwe "battery_temperature";
  inverter-temperature = goodwe "inverter_temperature_radiator";
  export-today = goodwe "today_energy_export";
  export-total = goodwe "total_energy_export";
  import-total = goodwe "meter_total_energy_import";

  # Bureau of Meteorology, set up with the names "BoM" (weather and warnings), "BoM forecast" and
  # "BoM observed". Its own defaults are the suburb and station, which would end up in here.
  weather = "weather.bom";
  weather-hourly = "weather.bom_hourly";
  warnings = "sensor.bom_warnings";
  forecast = name: day: "sensor.bom_forecast_${name}_${toString day}";
  observed = name: "sensor.bom_observed_${name}";

  # AdGuard Home
  adblock-switch = name: "switch.adguard_home_${name}";
  adblock = name: "sensor.adguard_home_${name}";

  # Others
  radar = "camera.radar"; # a Local file camera, of /var/lib/bom-radar/radar.gif
  openweather = name: "sensor.openweathermap_${name}";
  openweather-weather = "weather.openweathermap";
  router = name: "sensor.archer_ax53_${name}";
  speedtest = map (name: "sensor.speedtest_${name}") [ "download" "upload" "ping" ];
  telegram-update = "event.home_test_bot_update_event";

  # Made by helpers.nix
  average-temperature = "sensor.house_average_temperature";
  heater-threshold = "input_number.heater_activation_temperature";
  charge-energy = "sensor.battery_charge_energy";
  discharge-energy = "sensor.battery_discharge_energy";
  charge-at-full = "input_number.battery_charge_at_full";
  discharge-at-full = "input_number.battery_discharge_at_full";
  real-soc = "sensor.goodwe_battery_real_soc";
  time-to-empty = "sensor.battery_time_to_empty";
}
