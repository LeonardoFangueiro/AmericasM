using System.Collections;
using System.Reflection;

namespace CitizenFX.Core;

/// <summary>Marks a method as the handler of a FiveM event.</summary>
[AttributeUsage(AttributeTargets.Method, AllowMultiple = true)]
public sealed class EventHandlerAttribute(string name) : Attribute
{
    public string Name { get; } = name;
}

/// <summary>Marks a method as a console and chat command.</summary>
[AttributeUsage(AttributeTargets.Method, AllowMultiple = true)]
public sealed class CommandAttribute(string command, bool restricted = false) : Attribute
{
    public string Command { get; } = command;
    public bool Restricted { get; set; } = restricted;
}

/// <summary>Marks a method that runs every server tick.</summary>
[AttributeUsage(AttributeTargets.Method)]
public sealed class TickAttribute : Attribute { }

/// <summary>The parameter gets the player who sent the event (a <see cref="Player"/>, or their id as text).</summary>
[AttributeUsage(AttributeTargets.Parameter)]
public sealed class FromSourceAttribute : Attribute { }

/// <summary>
/// A FiveM server script. Every non-abstract class deriving from it is made once when the
/// resource starts, as on FiveM.
/// </summary>
public abstract class BaseScript : AmericasM.BaseScript
{
    /// <summary>Handlers by event name: <c>EventHandlers["name"] += new Action&lt;string&gt;(...)</c>.</summary>
    protected new EventHandlerDictionary EventHandlers { get; }

    /// <summary>This resource's exports (<c>Exports.Add</c>) and other resources' (<c>Exports["bank"].pay(...)</c>).</summary>
    protected new ExportDictionary Exports { get; }

    /// <summary>The connected players.</summary>
    protected PlayerList Players { get; } = new();

    /// <summary>The server-wide state bag.</summary>
    protected static StateBag GlobalState { get; } = new("global");

    /// <summary>Runs every server tick.</summary>
    protected new event Func<Task> Tick
    {
        add => base.Tick += value;
        remove => base.Tick -= value;
    }

    protected BaseScript()
    {
        EventHandlers = new EventHandlerDictionary(base.EventHandlers);
        Exports = new ExportDictionary(base.Exports);
        foreach (var m in GetType().GetMethods(BindingFlags.Instance | BindingFlags.Static | BindingFlags.Public | BindingFlags.NonPublic))
        {
            var target = m.IsStatic ? null : this;
            foreach (var ev in m.GetCustomAttributes<EventHandlerAttribute>())
            {
                EventHandlers.AddMethod(ev.Name, m, target);
            }
            foreach (var cmd in m.GetCustomAttributes<CommandAttribute>())
            {
                RegisterCommandMethod(cmd, m, target);
            }
            if (m.GetCustomAttribute<TickAttribute>() != null)
            {
                Func<Task> tick = () => m.Invoke(target, null) as Task ?? Task.CompletedTask;
                base.Tick += tick;
            }
        }
    }

    // FiveM command methods take (int source, List<object> args, string raw), any prefix of it,
    // or ([FromSource] Player, string[] args).
    static void RegisterCommandMethod(CommandAttribute cmd, MethodInfo m, object? target)
    {
        var ps = m.GetParameters();
        Action<int, List<object?>, string> handler = (src, args, raw) =>
        {
            var call = new object?[ps.Length];
            for (var i = 0; i < ps.Length; i++)
            {
                var t = ps[i].ParameterType;
                call[i] = i switch
                {
                    _ when t == typeof(Player) => src > 0 ? Player.FromHandle(src.ToString(System.Globalization.CultureInfo.InvariantCulture)) : null,
                    _ when t == typeof(string[]) => args.Select(a => a?.ToString() ?? "").ToArray(),
                    _ when t == typeof(List<object>) || t == typeof(List<object?>) => args,
                    _ when t == typeof(string) && i == ps.Length - 1 => raw,
                    _ => AmericasM.Codec.To(src, t),
                };
            }
            m.Invoke(target, call);
        };
        AmericasM.Natives.Call("RegisterCommand", cmd.Command, handler, cmd.Restricted);
    }

    /// <summary>A task that ends after <paramref name="msecs"/> milliseconds.</summary>
    public static new Task Delay(int msecs) => AmericasM.BaseScript.Delay(msecs);

    /// <summary>To this resource's and other resources' handlers on the server.</summary>
    public static new void TriggerEvent(string eventName, params object?[] args) =>
        AmericasM.BaseScript.TriggerEvent(eventName, Conv.OutAll(args));

    /// <summary>To every player's client scripts.</summary>
    public static void TriggerClientEvent(string eventName, params object?[] args) =>
        AmericasM.BaseScript.TriggerClientEvent(eventName, -1, Conv.OutAll(args));

    /// <summary>To one player's client scripts.</summary>
    public static void TriggerClientEvent(Player player, string eventName, params object?[] args) =>
        AmericasM.BaseScript.TriggerClientEvent(eventName, player.Id, Conv.OutAll(args));

    /// <summary>As <see cref="TriggerClientEvent(string, object[])"/>; the rate limit is not used.</summary>
    public static void TriggerLatentClientEvent(string eventName, int bytesPerSecond, params object?[] args) =>
        TriggerClientEvent(eventName, args);

    /// <summary>As <see cref="TriggerClientEvent(Player, string, object[])"/>; the rate limit is not used.</summary>
    public static void TriggerLatentClientEvent(Player player, string eventName, int bytesPerSecond, params object?[] args) =>
        TriggerClientEvent(player, eventName, args);

    /// <summary>Scripts here are found when the resource starts; this does nothing.</summary>
    public static void RegisterScript(BaseScript script) { }

    /// <summary>Does nothing (see <see cref="RegisterScript"/>).</summary>
    public static void UnregisterScript(BaseScript script) { }
}

/// <summary>FiveM's event handler dictionary.</summary>
public sealed class EventHandlerDictionary
{
    readonly AmericasM.EventHandlerDictionary inner;
    readonly Dictionary<string, EventHandlerEntry> entries = new();

    internal EventHandlerDictionary(AmericasM.EventHandlerDictionary inner) => this.inner = inner;

    public EventHandlerEntry this[string name]
    {
        get
        {
            if (!entries.TryGetValue(name, out var e))
            {
                e = new EventHandlerEntry(inner[name]);
                entries[name] = e;
                // On FiveM a C# handler also hears the event from clients.
                AmericasM.BaseScript.RegisterNetEvent(name);
            }
            return e;
        }
        set { }
    }

    public void Add(string name, Delegate handler) => _ = this[name] + handler;

    public void Remove(string name, Delegate handler) => _ = this[name] - handler;

    internal void AddMethod(string name, MethodInfo m, object? target) => this[name].AddWrapped(Conv.Wrap(m, target));
}

/// <summary>The handlers of one event.</summary>
public sealed class EventHandlerEntry
{
    readonly AmericasM.EventHandlerEntry inner;
    readonly Dictionary<Delegate, Delegate> wrapped = new();

    internal EventHandlerEntry(AmericasM.EventHandlerEntry inner) => this.inner = inner;

    internal void AddWrapped(Delegate w) => _ = inner + w;

    public static EventHandlerEntry operator +(EventHandlerEntry e, Delegate d)
    {
        var w = Conv.Wrap(d);
        e.wrapped[d] = w;
        _ = e.inner + w;
        return e;
    }

    public static EventHandlerEntry operator -(EventHandlerEntry e, Delegate d)
    {
        if (e.wrapped.Remove(d, out var w))
        {
            _ = e.inner - w;
        }
        return e;
    }
}

/// <summary>FiveM's exports.</summary>
public sealed class ExportDictionary
{
    readonly AmericasM.ExportDictionary inner;

    internal ExportDictionary(AmericasM.ExportDictionary inner) => this.inner = inner;

    /// <summary>Offers <paramref name="method"/> to other resources as <paramref name="name"/>.</summary>
    public void Add(string name, Delegate method) => inner.Add(name, Conv.Wrap(method));

    /// <summary>Another resource's exports, called as <c>Exports["bank"].pay(...)</c>.</summary>
    public dynamic this[string resourceName] => new ResourceExports(inner[resourceName]);
}

/// <summary>One resource's exports with FiveM values.</summary>
public sealed class ResourceExports : System.Dynamic.DynamicObject
{
    readonly AmericasM.ResourceExports inner;

    internal ResourceExports(AmericasM.ResourceExports inner) => this.inner = inner;

    public override bool TryInvokeMember(System.Dynamic.InvokeMemberBinder binder, object?[]? args, out object? result)
    {
        var all = inner.Invoke(binder.Name, Conv.OutAll(args ?? Array.Empty<object?>()));
        result = all.Count > 0 ? all[0] : null;
        return true;
    }
}

/// <summary>A connected player.</summary>
public class Player
{
    internal Player(string handle) => Handle = handle;

    internal static Player FromHandle(string handle) => new(handle);

    /// <summary>The player's id as text, as on FiveM.</summary>
    public string Handle { get; }

    internal int Id => int.TryParse(Handle, out var id) ? id : 0;

    public string Name => Native.API.GetPlayerName(Handle);
    public int Ping => Native.API.GetPlayerPing(Handle);
    public string EndPoint => Native.API.GetPlayerEndpoint(Handle);
    public int LastMsg => 0;
    public IdentifierCollection Identifiers => new(this);
    public StateBag State => new($"player:{Handle}");

    public void Drop(string reason) => Native.API.DropPlayer(Handle, reason);

    public void TriggerEvent(string eventName, params object?[] args) =>
        BaseScript.TriggerClientEvent(this, eventName, args);

    public override bool Equals(object? obj) => obj is Player p && p.Handle == Handle;
    public override int GetHashCode() => Handle.GetHashCode();
}

/// <summary>A player's identifiers: <c>player.Identifiers["license"]</c>.</summary>
public sealed class IdentifierCollection : IEnumerable<string>
{
    readonly Player player;

    internal IdentifierCollection(Player player) => this.player = player;

    /// <summary>The identifier of this type (without the <c>type:</c> prefix), or null.</summary>
    public string? this[string type]
    {
        get
        {
            var prefix = type + ":";
            var hit = this.FirstOrDefault(i => i.StartsWith(prefix, StringComparison.Ordinal));
            return hit?.Substring(prefix.Length);
        }
    }

    public IEnumerator<string> GetEnumerator()
    {
        var n = Native.API.GetNumPlayerIdentifiers(player.Handle);
        for (var i = 0; i < n; i++)
        {
            yield return Native.API.GetPlayerIdentifier(player.Handle, i);
        }
    }

    IEnumerator IEnumerable.GetEnumerator() => GetEnumerator();
}

/// <summary>The connected players: <c>Players[id]</c> or <c>foreach</c>.</summary>
public sealed class PlayerList : IEnumerable<Player>
{
    public Player? this[int netId] =>
        AmericasM.API.GetPlayers().Contains(netId) ? new Player(netId.ToString(System.Globalization.CultureInfo.InvariantCulture)) : null;

    public Player? this[string name] => this.FirstOrDefault(p => p.Name == name);

    public IEnumerator<Player> GetEnumerator() =>
        AmericasM.API.GetPlayers()
            .Select(id => new Player(id.ToString(System.Globalization.CultureInfo.InvariantCulture)))
            .GetEnumerator();

    IEnumerator IEnumerable.GetEnumerator() => GetEnumerator();
}

/// <summary>A state bag (<c>player.State["key"]</c>, <c>GlobalState</c>).</summary>
public sealed class StateBag
{
    readonly string bag;

    internal StateBag(string bag) => this.bag = bag;

    public dynamic? this[string key]
    {
        get => Get(key);
        set => Set(key, value, true);
    }

    public dynamic? Get(string key)
    {
        var all = AmericasM.Natives.Invoke("GetStateBag", bag, key);
        return all.Count > 0 ? all[0] : null;
    }

    public void Set(string key, object? value, bool replicated) =>
        AmericasM.Natives.Call("SetStateBag", bag, key, Conv.Out(value), replicated);
}

/// <summary>The server log.</summary>
public static class Debug
{
    public static void WriteLine(string text) => AmericasM.Debug.WriteLine(text);
    public static void WriteLine(string format, params object?[] args) => AmericasM.Debug.WriteLine(format, args);
    public static void WriteLine(object? value) => AmericasM.Debug.WriteLine(value?.ToString() ?? "");
    public static void Write(string text) => AmericasM.Debug.WriteLine(text);
}
