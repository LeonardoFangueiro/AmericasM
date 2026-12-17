# C# server scripts

A server resource can run C# alongside its Lua. Compiled assemblies (`.dll`) listed as server scripts run on .NET 8 over the resource's own Lua API. C# calls the same natives, sends the same events and uses the same exports as the resource's Lua, so a resource can mix both languages.

C# runs only on the server, and only for resources the server owner allows (see [Allow a resource](#allow-a-resource)).

## Write a script

Reference `AmericasM.Runtime.dll`, which ships in the server's `dotnet` folder, or the project in [`dotnet/AmericasM.Runtime`](../dotnet/AmericasM.Runtime). Mark the reference `Private="false"`, so your build does not copy the runtime:

```xml
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net8.0</TargetFramework>
    <Nullable>enable</Nullable>
    <ImplicitUsings>enable</ImplicitUsings>
  </PropertyGroup>
  <ItemGroup>
    <Reference Include="AmericasM.Runtime" HintPath="path\to\dotnet\AmericasM.Runtime.dll" Private="false" />
  </ItemGroup>
</Project>
```

When the resource starts, the server creates one instance of each non-abstract class that derives from `BaseScript`:

```csharp
using System.Numerics;
using AmericasM;

public class Bank : BaseScript
{
    public Bank()
    {
        // A net event: register it before players can send it.
        RegisterNetEvent("bank:deposit");
        EventHandlers["bank:deposit"] += new Action<int>(amount =>
        {
            Debug.WriteLine($"player {Source} deposits {amount}");
            TriggerClientEvent("bank:done", Source, amount);
        });

        // Other resources call it as exports.bank:balance(id) or exports["bank"].balance(id).
        Exports.Add("balance", new Func<int, int>(player => 100));

        RegisterCommand("where", (player, args, raw) =>
            Debug.WriteLine($"{player} is at {API.GetPlayerCoords(player)}"));

        Tick += async () =>
        {
            await Delay(60_000);
            TriggerEvent("bank:interest");
        };
    }
}
```

- `EventHandlers["name"] += ...` handles an event; the handler's parameters are converted from the event's arguments.
- `Source` is the player who sent the net event or command being handled (`source` in Lua), or 0.
- `Tick` runs every server tick. A handler that returns an unfinished task does not run again until the task finishes. `await Delay(ms)` continues on the server's thread.
- `Exports["other"].Call<int>("name", ...)` calls another resource's export; `dynamic` calls such as `((dynamic)Exports["other"]).name(...)` also work.
- `Natives.Call("Name", ...)`, `Natives.Call<T>("Name", ...)` and `Natives.Invoke("Name", ...)` call any function of the [Lua API](AMERICASM_LUA_API.md) by name. `Invoke` returns every result. `API` has typed versions of common ones.
- `Debug.WriteLine` writes to the server log.

### Values between C# and Lua

| C# | Lua |
| --- | --- |
| `bool`, numbers, `string` | the same |
| `null` | `nil` |
| arrays, `List<T>` | arrays |
| `Dictionary<string, T>`, other objects (their public properties) | tables |
| `Vector2`, `Vector3`, `Vector4` | tables with `x`, `y`, `z`, `w` |
| delegates | functions that call them |
| `LuaFunction` (call it with `Invoke`) | a Lua function |

An empty Lua table arrives as an empty list; asking for a dictionary also works.

## Add it to a resource

Put the built `.dll` in the resource and list it among the server scripts, after any Lua it uses. The C# loads after the resource's Lua:

```toml
[resource]
name = "bank"
version = "1.0.0"

[scripts]
server = ["server/main.lua", "bin/Bank.dll"]
```

Assemblies are checked against the resource's file hashes like every other script, and resource signing covers them as well. Libraries that your assembly references must sit next to it. Each resource loads into its own load context, which is unloaded when the resource stops.

## Allow a resource

.NET code is not sandboxed. It can read and write files, open connections and start programs with the server's permissions, and the Lua CPU watchdog cannot stop it. The server therefore runs C# only for the resources listed in `server.toml`:

```toml
[capabilities]
allow_csharp_resources = ["bank"]
```

A resource that lists assemblies but is not on the list does not start, and its error is written to the log. The panel's resource upload refuses `.dll` files, so C# resources have to be copied to the server by its owner.

The server needs the .NET 8 runtime (or newer) and looks for it under `DOTNET_ROOT`, then in the standard install folders. `AmericasM.Runtime.dll` and `AmericasM.Runtime.runtimeconfig.json` must be in the `dotnet` folder next to `americasm-server`. Release packages include them. To build them from source:

```powershell
dotnet build dotnet/AmericasM.Runtime -c Release -o target/release/dotnet
dotnet build dotnet/CitizenFX.Core.Server -c Release -o target/release/dotnet
```

## FiveM C# server resources

`CitizenFX.Core.Server.dll` ships in the same `dotnet` folder and gives FiveM's server C# API (namespace `CitizenFX.Core`) over this runtime. FiveM C# server resources build against it from source. Prebuilt FiveM assemblies reference the same assembly name, so they should load too, but that has not been tested with a real FiveM build yet. `americasm-cli import-fivem` keeps their `*.net.dll` server scripts and adds the FiveM layer (`americasm-compat-fivem`), which the `API.*` natives call into. The server owner still has to allow the resource (see [Allow a resource](#allow-a-resource)).

What works:
- `BaseScript` with `EventHandlers["name"] += new Action<...>(...)` (also from clients, as on FiveM), `[EventHandler("name")]`, `[Command("name")]`, `[Tick]`, `Tick +=`, `Delay`.
- `[FromSource] Player` (or `string`) parameters, `Player` (`Handle`, `Name`, `Identifiers["license"]`, `Ping`, `EndPoint`, `State`, `Drop`, `TriggerEvent`) and `Players`.
- `TriggerEvent`, `TriggerClientEvent` (all players or one `Player`), `TriggerLatentClientEvent` (without the rate limit).
- `Exports.Add` and `Exports["res"].fn(...)`, `GlobalState`, CitizenFX `Vector2`/`Vector3`/`Vector4`, `Debug.WriteLine`.
- `CitizenFX.Core.Native.API`: the common server natives (players and identifiers, convars, commands, resource state and metadata, KVP, routing buckets, state bags, `GetHashKey`, `CancelEvent`).

Not covered: client C# (AmericasM runs C# on the server only, and import-fivem leaves client assemblies out), entity classes such as `Ped` and `Vehicle` on the server, `Function.Call`, and natives outside the list above (calling one stops the script with a missing-method error, which names the native).
