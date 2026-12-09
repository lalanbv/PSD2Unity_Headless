using System;
using System.Collections.Generic;
using System.IO;
using Psd2UnityPro;
using SimpleJSON;
using UnityEditor;
using UnityEngine;
using UnityEngine.UI;
using Object = UnityEngine.Object;

public static class ButtonStateImportSmoke
{
    private const string Assets = "Assets/PSD2UIButtonImportSmoke";
    private const string Panel = "RtPanel";
    private const string ButtonPath = Panel + "/BtnClaim";
    private static readonly string[] States = { "normal", "highlighted", "pressed", "disabled" };
    private static readonly string[] Legacy = {
        ButtonPath + "--normal.png", ButtonPath + "--highlighted.png",
        ButtonPath + "--pressed.png", ButtonPath + "--disabled.png"
    };
    private static readonly string[] Mixed = {
        ButtonPath + "/normal/c_btn_green--normal.png", ButtonPath + "/highlighted/c_btn_green_hover.png",
        ButtonPath + "/pressed/c_btn_green_down.png", ButtonPath + "--disabled.png"
    };

    public static void Run()
    {
        string project = Path.GetFileName(Path.GetDirectoryName(Application.dataPath));
        Require(Application.isBatchMode && project.StartsWith("button-import-smoke-", StringComparison.Ordinal),
            "Use an isolated button-import-smoke project.");
        Require(!Directory.Exists(Assets), "Use a fresh fixture asset directory.");
        WriteTextures();
        AssetDatabase.Refresh(ImportAssetOptions.ForceSynchronousImport);

        var processor = new UGUIProcessor(new Setting());
        CheckImport(processor, MakeButton(null), Legacy);
        CheckImport(processor, MakeButton(Mixed), Mixed);
        ExpectInvalid(() => MakeButton(new[] { ButtonPath + "/normal/../c_wrong.png", Mixed[1], Mixed[2], Mixed[3] }), "state path");
        ExpectInvalid(() => MakeButton(new[] { ButtonPath + "/normal/c_wrong.jpg", Mixed[1], Mixed[2], Mixed[3] }), "state path");
        ExpectInvalid(() => MakeButton(new[] { Mixed[0], Mixed[1], Mixed[2], "" }), "state manifest");
        ExpectInvalid(() => MakeButton(Mixed, "\"normal\",\"normal\",\"pressed\",\"disabled\""), "duplicate");
        ExpectInvalid(() => MakeButton(null, "\"pressed\""), "no Normal");

        var target = new GameObject("MissingDependency", typeof(RectTransform));
        try
        {
            string parked = Assets + "/parked-pressed.png";
            string imported = Assets + "/" + Mixed[2];
            Require(string.IsNullOrEmpty(AssetDatabase.MoveAsset(imported, parked)), "Could not hide named Sprite.");
            try
            {
                ExpectInvalid(() => processor.Process(MakeButton(Mixed), target), Mixed[2]);
            }
            finally
            {
                Require(string.IsNullOrEmpty(AssetDatabase.MoveAsset(parked, imported)), "Could not restore named Sprite.");
            }
            Require(target.transform.childCount == 0, "Missing dependencies created a partial hierarchy.");
        }
        finally { Object.DestroyImmediate(target); }
        Debug.Log("BUTTON_STATE_IMPORT_SMOKE_PASSED legacy mixed all-states stable-repeat malformed missing state-lookup-0B");
    }

    private static void WriteTextures()
    {
        var texture = new Texture2D(2, 2, TextureFormat.RGBA32, false);
        try
        {
            for (int index = 0; index < States.Length; ++index)
            {
                texture.SetPixel(0, 0, new Color32((byte)(index * 50), 100, 200, 255));
                byte[] pixels = texture.EncodeToPNG();
                WriteTexture(Legacy[index], pixels);
                if (Mixed[index] != Legacy[index]) WriteTexture(Mixed[index], pixels);
            }
        }
        finally { Object.DestroyImmediate(texture); }
    }

    private static void WriteTexture(string path, byte[] pixels)
    {
        string asset = Assets + "/" + path;
        Directory.CreateDirectory(Path.GetDirectoryName(asset));
        File.WriteAllBytes(asset, pixels);
    }

    private static PsdNode MakeButton(string[] paths, string states = "\"normal\",\"highlighted\",\"pressed\",\"disabled\"")
    {
        string manifest = "\"buttonStates\":[" + states + "]";
        if (paths != null)
        {
            var entries = new string[States.Length];
            for (int index = 0; index < entries.Length; ++index)
            {
                entries[index] = "\"" + States[index] + "\":\"" + paths[index] + "\"";
            }
            manifest += ",\"buttonStatePaths\":{" + string.Join(",", entries) + "}";
        }
        string json = "{\"type\":\"root\",\"size\":{\"width\":80,\"height\":50},\"options\":{},\"children\":[" +
            "{\"type\":\"group\",\"name\":\"" + Panel + "\",\"relativePath\":\"" + Panel + "\",\"options\":{},\"size\":{},\"offset\":{},\"children\":[" +
            "{\"type\":\"button\",\"name\":\"BtnClaim\",\"relativePath\":\"" + ButtonPath +
            "\",\"options\":{" + manifest + "},\"size\":{\"width\":30,\"height\":20},\"offset\":{\"left\":8,\"top\":7},\"children\":[]}]}]}";
        return new PsdNode(Assets, new Dictionary<string, string>(), JSON.Parse(json));
    }

    private static void CheckImport(UGUIProcessor processor, PsdNode rootNode, string[] paths)
    {
        // 用同一份解析树连续导入，确认路径和 Sprite GUID 稳定。
        var metadata = new string[paths.Length];
        var guids = new string[paths.Length];
        PsdNode buttonNode = rootNode.children.Peek().children.Peek();
        string firstPath = buttonNode.AssetPathByState("normal");
        // 预热路径查询和分配计数，只统计反复查相同状态时的托管分配。
        Require(ReferenceEquals(firstPath, buttonNode.AssetPathByState("normal")), "Resource path was not resolved once.");
        GC.GetAllocatedBytesForCurrentThread();
        long before = GC.GetAllocatedBytesForCurrentThread();
        for (int index = 0; index < 4096; ++index) firstPath = buttonNode.AssetPathByState("normal");
        long allocated = GC.GetAllocatedBytesForCurrentThread() - before;
        Require(allocated == 0 && firstPath == Assets + "/" + paths[0], "State lookup allocated managed memory.");
        for (int run = 0; run < 2; ++run)
        {
            var target = new GameObject("ComposeTarget", typeof(RectTransform));
            try
            {
                processor.Process(rootNode, target);
                var button = target.transform.Find(Panel + "/BtnClaim").GetComponent<Selectable>();
                var image = button.GetComponent<Image>();
                Require(button.targetGraphic == image && button.transition == Selectable.Transition.SpriteSwap, "Incorrect button binding.");
                var state = button.spriteState;
                var sprites = new[] { image.sprite, state.highlightedSprite, state.pressedSprite, state.disabledSprite };
                for (int index = 0; index < paths.Length; ++index)
                {
                    string path = Assets + "/" + paths[index];
                    Require(sprites[index] && AssetDatabase.GetAssetPath(sprites[index]) == path, "Incorrect sprite: " + path);
                    string guid = AssetDatabase.AssetPathToGUID(path);
                    string meta = File.ReadAllText(path + ".meta");
                    if (run == 0)
                    {
                        guids[index] = guid;
                        metadata[index] = meta;
                    }
                    else
                    {
                        Require(guid == guids[index] && meta == metadata[index], "Reimport changed Sprite identity: " + path);
                    }
                }
            }
            finally { Object.DestroyImmediate(target); }
        }
    }

    private static void ExpectInvalid(Action action, string diagnostic)
    {
        try { action(); }
        catch (InvalidDataException e)
        {
            Require(e.Message.IndexOf(diagnostic, StringComparison.Ordinal) >= 0, "Unexpected diagnostic: " + e.Message);
            return;
        }
        throw new InvalidOperationException("Expected a failed import: " + diagnostic);
    }

    private static void Require(bool condition, string message)
    {
        if (!condition) throw new InvalidOperationException(message);
    }
}
