import { useState } from 'react';
import {
  Alert, Button, Card, Checkbox, Col, Empty, Form, Input, InputNumber, Modal, Popconfirm, Row,
  Select, Space, Tag, Tooltip, Typography,
} from 'antd';
import {
  DeleteOutlined, DesktopOutlined, EditOutlined, PlusOutlined,
} from '@ant-design/icons';
import { periodSuffix, devicesLabel } from '../lib/plans.js';
import Hint from './Hint.jsx';

// A plan IS the channel package: the categories selected here are exactly what
// its customers receive, and the same list is printed on the info channel as
// "what you get". A plan with nothing selected sells nothing — its customers see
// only Информация — so that case is called out rather than left to be guessed.
export default function PlansCard({ state, api, withRegen, categories = [] }) {
  const gatewayOn = !!state?.gateway?.enabled;
  const plans = state?.plans || [];
  const sources = state?.sources || [];
  const sourceNameById = new Map(sources.map((s) => [s.id, s.name]));
  const mirrorGroups = sources
    .filter((s) => !s.mirror_of)
    .map((primary) => ({
      primary,
      mirrors: sources.filter((m) => m.mirror_of === primary.id),
    }))
    .filter((g) => g.mirrors.length > 0);
  const [open, setOpen] = useState(false);
  const [editing, setEditing] = useState(null);
  const [form] = Form.useForm();

  // Информация is granted to everyone unconditionally, so it is not sellable.
  const sellable = categories.filter((c) => !c.builtin);
  const nameById = new Map(categories.map((c) => [c.id, c.name]));

  const openDialog = (plan) => {
    setEditing(plan || null);
    const source_overrides = {};
    for (const { primary } of mirrorGroups) {
      source_overrides[primary.id] = plan?.source_overrides?.[primary.id] || '';
    }
    form.setFieldsValue({
      name: plan?.name || '',
      price_eur: plan ? plan.price_cents / 100 : null,
      billing_period: plan?.billing_period || '',
      category_ids: plan?.category_ids || [],
      max_devices: plan?.max_devices ?? 0,
      source_overrides,
    });
    setOpen(true);
  };

  const save = async () => {
    const v = await form.validateFields();
    const payload = {
      name: v.name.trim(),
      price_eur: Number(v.price_eur),
      billing_period: v.billing_period || '',
      category_ids: v.category_ids || [],
      max_devices: Number(v.max_devices) || 0,
      ...(mirrorGroups.length ? { source_overrides: v.source_overrides || {} } : {}),
    };
    await withRegen(
      'Сохранение тарифа',
      async () => {
        if (editing) await api.patch(`/admin/api/plans/${editing.id}`, payload);
        else await api.post('/admin/api/plans', payload);
        setOpen(false);
      },
      { success: 'Тариф сохранён' },
    );
  };

  const remove = (plan) => withRegen(
    'Удаление тарифа',
    () => api.del(`/admin/api/plans/${plan.id}`),
    { success: 'Тариф удалён' },
  );

  const emptyPlans = plans.filter((p) => !(p.category_ids || []).length);

  return (
    <Card
      title="Тарифы и пакеты каналов"
      extra={(
        <Button type="primary" icon={<PlusOutlined />} onClick={() => openDialog(null)}>
          Добавить тариф
        </Button>
      )}
    >
      {!sellable.length ? (
        <Alert
          type="info"
          showIcon
          style={{ marginBottom: 16 }}
          message={<span>Категорий ещё нет <Hint text="Сначала загрузите плейлист провайдера в разделе «Плейлист» — тогда категории можно будет включить в тариф." /></span>}
        />
      ) : null}
      {!gatewayOn && plans.some((p) => p.max_devices > 0) ? (
        <Alert
          type="warning"
          showIcon
          style={{ marginBottom: 16 }}
          message={<span>Лимит устройств не действует: шлюз потоков выключен <Hint text="Одновременные просмотры сервер видит только через шлюз. Включите его в разделе «Плейлист» → «Доступ»." /></span>}
        />
      ) : null}
      {sellable.length && emptyPlans.length ? (
        <Alert
          type="warning"
          showIcon
          style={{ marginBottom: 16 }}
          message={`В тарифе не выбрано ни одной категории: ${emptyPlans.map((p) => p.name).join(', ')}`}
        />
      ) : null}

      {plans.length ? (
        <Row gutter={[16, 16]}>
          {plans.map((p) => {
            const ids = p.category_ids || [];
            return (
              <Col key={p.id} xs={24} sm={12} lg={8}>
                <Card
                  size="small"
                  style={{ height: '100%' }}
                  title={(
                    <Space direction="vertical" size={0}>
                      <span>{p.name}</span>
                      <Typography.Text type="secondary">{`${p.price}${periodSuffix(p.billing_period)}`}</Typography.Text>
                    </Space>
                  )}
                  extra={(
                    <Space size={4}>
                      <Tooltip title="Изменить">
                        <Button size="small" type="text" icon={<EditOutlined />} aria-label="Изменить" onClick={() => openDialog(p)} />
                      </Tooltip>
                      <Popconfirm
                        title={`Удалить тариф «${p.name}»?`}
                        okText="Удалить"
                        okButtonProps={{ danger: true }}
                        onConfirm={() => remove(p)}
                      >
                        <Button size="small" type="text" danger icon={<DeleteOutlined />} aria-label="Удалить" />
                      </Popconfirm>
                    </Space>
                  )}
                >
                  <Space size={12} wrap>
                    <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                      {`Категорий в тарифе: ${ids.length}`}
                    </Typography.Text>
                    <Typography.Text type="secondary" style={{ fontSize: 12 }}>
                      <DesktopOutlined style={{ marginRight: 4 }} />
                      {devicesLabel(p.max_devices)}
                    </Typography.Text>
                  </Space>
                  <div style={{ marginTop: 8 }}>
                    {ids.length ? (
                      <Space size={[4, 4]} wrap>
                        {ids.map((id) => (
                          <Tag key={id} color={nameById.has(id) ? 'blue' : 'default'}>
                            {nameById.get(id) || 'удалённая категория'}
                          </Tag>
                        ))}
                      </Space>
                    ) : (
                      <Typography.Text type="warning">
                        Категории не выбраны — только «Информация»
                      </Typography.Text>
                    )}
                  </div>
                  {Object.keys(p.source_overrides || {}).length ? (
                    <div style={{ marginTop: 8 }}>
                      <Space size={[4, 4]} wrap>
                        {Object.entries(p.source_overrides).map(([primaryId, mirrorId]) => (
                          <Tag key={primaryId} color="geekblue">
                            {`${sourceNameById.get(primaryId) || primaryId} → ${sourceNameById.get(mirrorId) || mirrorId}`}
                          </Tag>
                        ))}
                      </Space>
                    </div>
                  ) : null}
                </Card>
              </Col>
            );
          })}
        </Row>
      ) : <Empty description="Тарифов пока нет. Добавьте тариф, чтобы назначать его клиентам." />}

      <Modal
        open={open}
        width={640}
        title={editing ? 'Изменить тариф' : 'Добавить тариф'}
        okText="Сохранить"
        cancelText="Отмена"
        onOk={save}
        onCancel={() => setOpen(false)}
        forceRender
      >
        <Form form={form} layout="vertical">
          <Form.Item name="name" label="Название тарифа" rules={[{ required: true, message: 'Укажите название' }, { max: 80 }]}>
            <Input maxLength={80} />
          </Form.Item>
          <Form.Item name="price_eur" label="Цена (EUR)" rules={[{ required: true, message: 'Укажите корректную цену' }]}>
            {/* Both "9,99" and "9.99" are accepted: Russian keyboards type a comma. */}
            <InputNumber
              min={0}
              step={0.01}
              addonAfter="€"
              parser={(v) => String(v ?? '').replace(',', '.').replace(/[^\d.-]/g, '')}
              style={{ width: '100%' }}
            />
          </Form.Item>
          <Form.Item name="billing_period" label="Период оплаты">
            <Select
              options={[
                { value: '', label: 'Разовый / без периода' },
                { value: 'month', label: 'Ежемесячно (/мес.)' },
                { value: 'year', label: 'Ежегодно (/год)' },
              ]}
            />
          </Form.Item>

          <Form.Item
            name="max_devices"
            label="Устройств одновременно"
            tooltip="Сколько устройств могут смотреть каналы этого тарифа в одно и то же время. 0 — без ограничений. Для отдельного клиента можно задать своё значение в его карточке. Работает только при включённом шлюзе потоков."
          >
            <InputNumber min={0} max={100} precision={0} style={{ width: 160 }} addonAfter="устр." />
          </Form.Item>

          <Form.Item
            name="category_ids"
            label="Категории, входящие в тариф"
            tooltip="Клиент на этом тарифе получает только отмеченные категории (плюс «Информация»). Этот же список показывается на инфоканале как содержимое тарифа."
          >
            <CategoryPicker categories={sellable} />
          </Form.Item>

          {mirrorGroups.map(({ primary, mirrors }) => (
            <Form.Item
              key={primary.id}
              name={['source_overrides', primary.id]}
              label={`Источник потоков для «${primary.name}»`}
              tooltip="Какой вариант источника используют клиенты этого тарифа. Названия каналов и категорий остаются общими, меняются только ссылки на потоки (и доступность каналов, которых нет в зеркале)."
            >
              <Select
                options={[
                  { value: '', label: `${primary.name} (основной)` },
                  ...mirrors.map((m) => ({ value: m.id, label: m.name })),
                ]}
              />
            </Form.Item>
          ))}
        </Form>
      </Modal>
    </Card>
  );
}

// Checkbox list with select-all / clear, scrollable so a provider with dozens of
// groups doesn't push the dialog off screen.
function CategoryPicker({ categories, value = [], onChange }) {
  if (!categories.length) {
    return <Typography.Text type="secondary">Категорий пока нет — загрузите плейлист.</Typography.Text>;
  }
  const allIds = categories.map((c) => c.id);
  return (
    <Space direction="vertical" size={8} style={{ width: '100%' }}>
      <Space>
        <Button size="small" onClick={() => onChange(allIds)}>Выбрать все</Button>
        <Button size="small" onClick={() => onChange([])}>Снять все</Button>
        <Typography.Text type="secondary">{`выбрано ${value.length} из ${categories.length}`}</Typography.Text>
      </Space>
      <div style={{
        maxHeight: 260, overflowY: 'auto', border: '1px solid #f0f0f0', borderRadius: 8, padding: 12,
      }}
      >
        <Checkbox.Group value={value} onChange={onChange} style={{ width: '100%' }}>
          <Row gutter={[8, 8]}>
            {categories.map((c) => (
              <Col key={c.id} xs={24} sm={12}>
                <Checkbox value={c.id} disabled={!c.enabled}>
                  {c.name}
                  <Typography.Text type="secondary" style={{ fontSize: 12, marginLeft: 6 }}>
                    {c.enabled ? `(${c.channels_enabled})` : '(выключена)'}
                  </Typography.Text>
                </Checkbox>
              </Col>
            ))}
          </Row>
        </Checkbox.Group>
      </div>
    </Space>
  );
}
