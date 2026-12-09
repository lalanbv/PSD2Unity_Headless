(function () {
    var directory = new File($.fileName).parent;
    var output = new File(directory.fsName + '/results.tsv');
    output.encoding = 'UTF-8';
    if (!output.open('w')) throw Error('Cannot open render report');
    var dialogs = app.displayDialogs;
    var units = app.preferences.rulerUnits;
    var previous = app.documents.length ? app.activeDocument : null;
    var source = null;
    var layers = {};

    function indexLayers(children) {
        for (var i = 0; i < children.length; i++) {
            var child = children[i];
            if (layers[child.id]) throw Error('Duplicate layer ID: ' + child.id);
            layers[child.id] = child;
            if (child.typename === 'LayerSet') indexLayers(child.layers);
        }
    }

    function removeExcluded(original, copy, excluded) {
        if (original.typename !== 'LayerSet') return;
        for (var i = original.layers.length - 1; i >= 0; i--) {
            var child = original.layers[i];
            if (excluded[child.id]) copy.layers[i].remove();
            else removeExcluded(child, copy.layers[i], excluded);
        }
    }

    function saveSelection(ids, excluded, key) {
        var work = null;
        try {
            var profile = source.colorProfileType === ColorProfile.NONE ? '' : source.colorProfileName;
            work = app.documents.add(source.width, source.height, source.resolution,
                'PSD2UI render', NewDocumentMode.RGB, DocumentFill.TRANSPARENT, 1,
                BitsPerChannelType.EIGHT, profile);
            for (var i = ids.length - 1; i >= 0; i--) {
                var layer = layers[ids[i]];
                if (!layer) throw Error('Missing source layer ID: ' + ids[i]);
                app.activeDocument = source;
                var copy = layer.duplicate(work, ElementPlacement.PLACEATBEGINNING);
                app.activeDocument = work;
                copy.visible = true;
                removeExcluded(layer, copy, excluded);
            }
            work.mergeVisibleLayers();
            var bounds = work.activeLayer.bounds;
            var box = [Math.floor(bounds[0].as('px')), Math.floor(bounds[1].as('px')),
                Math.ceil(bounds[2].as('px')), Math.ceil(bounds[3].as('px'))];
            if (box[0] >= box[2] || box[1] >= box[3]) {
                output.writeln(key + '\tempty');
                return;
            }
            work.crop(box);
            if (work.width.as('px') !== box[2] - box[0] || work.height.as('px') !== box[3] - box[1]) {
                throw Error('Unexpected crop bounds: ' + box);
            }
            work.saveAs(new File(directory.fsName + '/' + key + '.png'), new PNGSaveOptions(), true, Extension.LOWERCASE);
            output.writeln(key + '\t' + box.join(','));
        } finally {
            if (work) work.close(SaveOptions.DONOTSAVECHANGES);
        }
    }

    try {
        app.displayDialogs = DialogModes.NO;
        app.preferences.rulerUnits = Units.PIXELS;
        source = app.open(new File(directory.fsName + '/input.psd'));
        indexLayers(source.layers);
        for (var i = 0; i < psd2uiJobs.length; i++) {
            var job = psd2uiJobs[i];
            try {
                var excluded = {};
                for (var j = 0; j < job.excluded.length; j++) excluded[job.excluded[j]] = true;
                if (job.backdrop.length) saveSelection(job.backdrop, excluded, job.key + '-before');
                saveSelection([job.target].concat(job.backdrop), excluded, job.key);
            } catch (error) {
                throw Error('Layer ' + job.target + ': ' + String(error) + ' (line ' + error.line + ')');
            }
        }
    } catch (error) {
        output.writeln('ERROR\t' + String(error).replace(/[\r\n\t]+/g, ' ') + ' (line ' + error.line + ')');
    } finally {
        if (source) source.close(SaveOptions.DONOTSAVECHANGES);
        if (previous) app.activeDocument = previous;
        app.preferences.rulerUnits = units;
        app.displayDialogs = dialogs;
        output.close();
    }
})();
