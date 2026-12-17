using CitizenFX.Core;
using static CitizenFX.Core.Native.API;

// Written the way FiveM server resources are: attributes, Player, CitizenFX vectors, API.*.
public class Shop : BaseScript
{
    int ticks;

    public Shop()
    {
        EventHandlers["cfx:buy"] += new Action<Player, string, int>(OnBuy);
        EventHandlers["cfx:where"] += new Action<Vector3>(v =>
            Debug.WriteLine($"where {v.X} {v.Y} {v.Z} {v.DistanceTo(Vector3.Zero):0}"));
        Exports.Add("price", new Func<string, int>(item => item == "bread" ? 5 : 0));
        Exports.Add("spot", new Func<Vector3>(() => new Vector3(1f, 2f, 3f)));
        Tick += OnTick;
    }

    void OnBuy([FromSource] Player buyer, string item, int count)
    {
        Debug.WriteLine($"buy {buyer?.Handle} {item} {count}");
        TriggerClientEvent(buyer, "cfx:bought", item, new Vector3(4f, 5f, 6f));
    }

    [EventHandler("cfx:attr")]
    void OnAttr([FromSource] string src, int n)
    {
        Debug.WriteLine($"attr {src} {n * 2} {GetCurrentResourceName()} {GetResourceMetadata(GetCurrentResourceName(), "version", 0)}");
        dynamic bank = Exports["bank"];
        Debug.WriteLine($"bank {(int)bank.balance(3)}");
    }

    [Command("cfxcmd")]
    void OnCommand(int source, List<object> args, string raw) =>
        Debug.WriteLine($"cfxcmd {source} {args.Count} {raw}");

    [Tick]
    async Task Every()
    {
        ticks++;
        if (ticks == 2)
        {
            await Delay(0);
            TriggerEvent("cfx:ticked", new Vector3(7f, 8f, 9f), Players.Count());
        }
    }

    Task OnTick() => Task.CompletedTask;
}
