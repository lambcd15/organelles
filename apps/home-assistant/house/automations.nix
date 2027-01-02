e:

let
  # Telegram: with no target, the message goes to the bot's first allowed chat
  tell = message: { action = "telegram_bot.send_message"; data = { inherit message; }; };
  tell-titled = title: message: { action = "telegram_bot.send_message"; data = { inherit title message; }; };
  set-mode = entity_id: hvac_mode: {
    action = "climate.set_hvac_mode";
    target = { inherit entity_id; };
    data = { inherit hvac_mode; };
  };
  turn = on: entity_id: {
    action = "homeassistant.turn_${if on then "on" else "off"}";
    target = { inherit entity_id; };
  };
  automation = id: alias: triggers: conditions: actions: {
    inherit id alias triggers conditions actions;
    mode = "single";
  };

  at = time: { trigger = "time"; at = time; };
  event = event_type: { trigger = "event"; inherit event_type; };
  turned = to: entity_id: {
    trigger = "state";
    inherit entity_id to;
    from = if to == "on" then "off" else "on";
  };
  crosses = entity_id: bounds: { trigger = "numeric_state"; inherit entity_id; } // bounds;
  is = entity_id: bounds: { condition = "numeric_state"; inherit entity_id; } // bounds;
  in-mode = entity_id: state: { condition = "state"; inherit entity_id state; };
  between = after: before: { condition = "time"; inherit after before; };

  # Heat for an hour, saying so at both ends
  heat-for-an-hour = started: stopped: [
    (set-mode e.heater "heat")
    (tell started)
    { delay.hours = 1; }
    (set-mode e.heater "off")
    (tell stopped)
  ];

  show = entity_id: "{{ states('${entity_id}') }}";
  forecast = day: name: show (e.forecast name day);
  temperatures = day: "Min: ${forecast day "temp_min"}°C Max: ${forecast day "temp_max"}°C";
  rain = day: "${forecast day "rain_amount_range"} (mm) ${forecast day "rain_chance"} %";
  # What a command to the bot sets off; the automations below listen for the events
  commands = {
    "/status" = "status_send";
    "/weather" = "weather_send";
    "/forecast_1day" = "forecast_1day_send";
    "/forecast_3day" = "forecast_3day_send";
    "/radar" = "send_radar_gif";
  };
  bot-said = command: {
    condition = "state";
    entity_id = e.telegram-update;
    attribute = "command";
    state = command;
  };
  keyboard = [ "/commands, /weather, /status" "/forecast_1day, /forecast_3day" "/radar" ];
in {
  script = let
    fan = alias: fan_mode: {
      inherit alias;
      icon = "mdi:air-conditioner";
      sequence = [ { action = "climate.set_fan_mode"; target.entity_id = e.ac; data = { inherit fan_mode; }; } ];
    };
  in {
    ac_low = fan "AC low" "low";
    ac_medium = fan "AC medium" "medium";
    ac_high = fan "AC high" "high";
    ac_auto = fan "AC auto" "auto";
    lounge_light_on = { alias = "Lounge light on"; sequence = [ (turn true e.lounge-light) ]; };
    lounge_light_off = { alias = "Lounge light off"; sequence = [ (turn false e.lounge-light) ]; };
    heater_on_1hr = {
      alias = "Heater on 1hr";
      icon = "mdi:radiator";
      sequence = heat-for-an-hour "Heater active 1hr" "Heater inactive";
    };
  };

  automation = [
    # Lights
    (automation "lounge_light_sunset" "Lounge light at sunset"
      [ { trigger = "sun"; event = "sunset"; } ] [ ]
      [ { action = "script.lounge_light_on"; } ])
    (automation "lounge_light_low_light" "Lounge light on low light"
      [ (crosses e.front-illuminance { below = 75; }) ] [ (between "16:00:00" "22:00:00") ]
      [ { action = "script.lounge_light_on"; } ])
    (automation "lounge_light_off" "Lounge light off"
      [ (at "21:25:00") ] [ ]
      [ { action = "script.lounge_light_off"; } ])
    (automation "front_light_on" "Front light on"
      [ (turned "on" e.front-motion) ]
      [ (between "05:00:00" "23:00:00") (is e.front-illuminance { below = 50; }) ]
      [
        { action = "light.turn_on"; target.entity_id = e.front-light; data.brightness_pct = 100; }
        { delay.minutes = 1; }
        (turn false e.front-light)
      ])

    # Heater
    (automation "house_heater" "House heater"
      [ { trigger = "time_pattern"; minutes = "/5"; } ]
      [
        (is e.average-temperature { below = e.heater-threshold; })
        (is e.battery-soc { above = 99; })
        (is e.pv-power { above = 2000; })
        (in-mode e.heater "off")
      ]
      (heat-for-an-hour "Automatic heater active" "Automatic heater inactive"))
    (automation "winter_morning_heater" "Winter morning heater"
      [ (at "05:20:00" // { weekday = [ "mon" "tue" "wed" "thu" "fri" ]; }) ]
      [
        (is e.average-temperature { below = e.heater-threshold; })
        (is e.battery-soc { above = 30; })
      ]
      (heat-for-an-hour "Heater active" "Heater inactive"))
    (automation "panel_heater_off_low_solar" "Panel heater off low solar"
      [ (crosses e.pv-power { below = 2000; for.minutes = 15; }) ]
      [ (in-mode e.heater "heat") ]
      [ (set-mode e.heater "off") (tell "Automatic heater inactive") ])

    # House battery
    (automation "solar_battery_low" "Solar battery message"
      [ (crosses e.battery-soc { below = 15; }) ] [ ]
      [ (tell "House battery <15%, GRID connection soon") ])
    (automation "solar_battery_full" "Battery 100%"
      [ (crosses e.battery-soc { above = 99; }) ] [ ]
      [ (tell "House battery 100%") ])
    (automation "record_discharge_at_full" "Record battery energy at 100%"
      [ { trigger = "state"; entity_id = e.battery-soc; to = "100"; } ] [ ]
      (map ({ number, energy }: {
        action = "input_number.set_value";
        target.entity_id = number;
        data.value = "{{ states('${energy}') | float }}";
      }) [
        { number = e.discharge-at-full; energy = e.discharge-energy; }
        { number = e.charge-at-full; energy = e.charge-energy; }
      ]))

    # Garage door and sensor batteries
    (automation "garage_door_open" "Garage door open"
      [ (turned "on" e.garage-door) ] [ ] [ (tell "Garage Door Open") ])
    (automation "garage_door_closed" "Garage door closed"
      [ (turned "off" e.garage-door) ] [ ] [ (tell "Garage Door Closed") ])
    (automation "garage_door_battery" "Garage door sensor low battery"
      [ (crosses e.garage-door-battery { below = 20; }) ] [ ] [ (tell "Charge Garage door sensor") ])
    (automation "front_motion_battery" "Motion sensor low battery"
      [ (crosses e.front-motion-battery { below = 20; }) ] [ ] [ (tell "Charge FRONT motion sensor") ])

    # Telegram bot
    (automation "telegram_commands" "Telegram commands"
      [ { trigger = "state"; entity_id = e.telegram-update; } ] [ ]
      [
        {
          choose = builtins.attrValues (builtins.mapAttrs (command: sends: {
            conditions = [ (bot-said command) ];
            sequence = [ { event = sends; } ];
          }) commands);
        }
      ])
    (automation "telegram_keyboard" "Telegram command list"
      [ { trigger = "state"; entity_id = e.telegram-update; } ]
      [ (bot-said [ "/commands" "/start" ]) ]
      [ { action = "telegram_bot.send_message"; data = { message = "Commands"; inherit keyboard; }; } ])

    # Messages
    (automation "morning_weather" "Time trigger weather"
      [ (at "06:00:00") ] [ ] [ { event = "weather_send"; } ])
    (automation "weather_send" "Current weather send" [ (event "weather_send") ] [ ] [
      (tell-titled "Hello, weather today is ${forecast 0 "short_text"}" ''
        Min: ${forecast 0 "temp_min"}°C Current: ${show (e.observed "temp")}°C Max: ${forecast 0 "temp_max"}°C
        Feels like: ${show (e.observed "temp_feels_like")}°C Internal: ${show e.average-temperature}°C Humidity: ${show (e.observed "humidity")}% UV: ${forecast 0 "uv_max_index"}
        Expected rain: ${rain 0}
        Fire department Danger: ${forecast 0 "fire_danger"}
        Wind speed: ${show (e.observed "wind_speed_kilometre")}km/h

        ${forecast 0 "extended_text"}

        ${forecast 0 "uv_forecast"}
        Sunset ${forecast 0 "astronomical_sunset_time"}
      '')
    ])
    (automation "forecast_1day_send" "Forecast 1 day send" [ (event "forecast_1day_send") ] [ ] [
      (tell ''
        Hello, forecast for tomorrow is ${forecast 1 "short_text"}
        ${temperatures 1} UV: ${forecast 1 "uv_max_index"}
        Expected rain: ${rain 1}
        Fire department Danger: ${forecast 1 "fire_danger"}

        ${forecast 1 "extended_text"}

        ${forecast 1 "uv_forecast"}
        Sunset ${forecast 1 "astronomical_sunset_time"}
      '')
    ])
    (automation "forecast_3day_send" "Forecast 3 day" [ (event "forecast_3day_send") ] [ ] [
      (tell (builtins.concatStringsSep "\n" (map (day: ''
        ${toString day} day: ${forecast day "icon_descriptor"}
        ${temperatures day} UV: ${forecast day "uv_max_index"}
        Rain ${rain day}
        Fire Danger: ${forecast day "fire_danger"}
        ${forecast day "uv_forecast"}
      '') [ 1 2 3 ])))
    ])
    (automation "status_send" "House status send" [ (event "status_send") ] [ ] [
      (tell-titled "*House Status:*" ''
        External: ${show (e.observed "temp")}°C Internal: ${show e.average-temperature}°C Humidity: ${show (e.observed "humidity")}%
        Power: ${show e.consumption}W, solar: ${show e.grid-power}W
        Battery SOC: ${show e.battery-soc}%
      '')
    ])

    (automation "send_radar_gif" "Send radar" [ (event "send_radar_gif") ] [ ]
      [ { action = "telegram_bot.send_document"; data.file = "/var/lib/bom-radar/radar.gif"; } ])

    # Upkeep
    (automation "speed_test" "Speed test"
      [ { trigger = "time_pattern"; minutes = "/10"; } ] [ ]
      [ { action = "homeassistant.update_entity"; data.entity_id = e.speedtest; } ])
    (automation "restart_on_backup_failure" "Restart HA on backup failure"
      [ { trigger = "state"; entity_id = "event.backup_automatic_backup"; attribute = "event_type"; to = "failed"; } ] [ ]
      [
        (set-mode e.heater "off")
        (set-mode e.ac "off")
        (tell-titled "Home assistant restarting" "All automations off")
        {
          action = "notify.persistent_notification";
          data = {
            title = "Automatic Backup Failed";
            message = "Backup failed due to {{ state_attr('event.backup_automatic_backup', 'failed_reason') }}. Restarting Core.";
          };
        }
        { action = "homeassistant.restart"; }
      ])
  ];
}
