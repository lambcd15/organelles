# Sensors worked out from other sensors, and the numbers set by hand
e:

let
  battery-capacity = 19200; # Wh
  template-sensor = name: unique_id: unit: state: extra: {
    inherit name unique_id state;
    unit_of_measurement = unit;
    state_class = "measurement";
  } // extra;
  known = ids: "{{ ${builtins.concatStringsSep " and " (map (id: "has_value('${id}')") ids)} }}";
  energy = name: source: extra: {
    platform = "integration";
    inherit name source;
    unique_id = builtins.replaceStrings [ " " ] [ "_" ] name;
    method = "left";
    round = 2;
  } // extra;
  full-mark = name: {
    inherit name;
    min = 0;
    max = 50000000;
    step = 0.01;
    mode = "box";
    unit_of_measurement = "Wh";
  };
in {
  input_number = {
    battery_discharge_at_full = full-mark "Battery discharge at 100%";
    battery_charge_at_full = full-mark "Battery charge at 100%";
    heater_activation_temperature = {
      name = "Heater activation temperature";
      min = 10;
      max = 20;
      step = 1;
      mode = "box";
      unit_of_measurement = "°C";
    };
  };

  template = [
    {
      sensor = [
        (template-sensor "Battery charging" "battery_charging" "W"
          "{{ [-(states('${e.battery-power}') | float(0)), 0] | max }}" { device_class = "power"; })
        (template-sensor "Battery discharge" "battery_discharge" "W"
          "{{ [states('${e.battery-power}') | float(0), 0] | max }}" { device_class = "power"; })
        # Counted from the energy in and out since the battery last read 100%
        (template-sensor "GoodWe battery real SOC" "goodwe_battery_real_soc" "%" ''
          {% set used = states('${e.discharge-energy}') | float - states('${e.discharge-at-full}') | float %}
          {% set charged = states('${e.charge-energy}') | float - states('${e.charge-at-full}') | float %}
          {{ (100 - (used - charged) / ${toString battery-capacity} * 100) | round(2) }}
        '' {
          device_class = "battery";
          availability = known [ e.discharge-energy e.discharge-at-full e.charge-energy e.charge-at-full ];
        })
        (template-sensor "Battery time to empty" "battery_time_to_empty" "h" ''
          {{ (${toString battery-capacity} * states('${e.battery-soc}') | float / 100
              / states('${e.consumption}') | float) | round(2) }}
        '' {
          availability = "{{ has_value('${e.battery-soc}') and states('${e.consumption}') | float(0) > 0 }}";
        })
      ];
    }
  ];

  sensor = [
    {
      platform = "min_max";
      name = "House average temperature";
      unique_id = "house_average_temperature";
      type = "mean";
      round_digits = 2;
      entity_ids = e.ac-temperatures;
    }
    (energy "Battery charge energy" "sensor.battery_charging" { })
    (energy "Battery discharge energy" "sensor.battery_discharge" { })
    (energy "Battery power usage" e.battery-power { method = "trapezoidal"; unit_prefix = "k"; })
    (energy "House consumption kWh" e.consumption { unit_prefix = "k"; })
  ];

  utility_meter = {
    battery_charge_meter_today = {
      name = "Battery charge meter today";
      source = e.charge-energy;
      cycle = "daily";
    };
    battery_discharge_meter_today = {
      name = "Battery discharge meter today";
      source = e.discharge-energy;
      cycle = "daily";
    };
  };
}
